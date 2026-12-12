//! GTK4 interface in the DeaDBeeF / foobar2000 mould: menu bar, transport row with seek bar,
//! tabbed playlists with columns, status bar.

use crate::db::Db;
use crate::engine::{Cmd, Event, Player};
use crate::remote::{self, Call};
use serde_json::json;
use crate::track::{fmt_time, Track};
use gtk::prelude::*;
use gtk::{gio, glib, pango};
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

struct Tab {
    id: i64,
    store: gio::ListStore,
    sel: gtk::MultiSelection,
    page: gtk::Widget,
}

struct Ui {
    win: gtk::ApplicationWindow,
    notebook: gtk::Notebook,
    status: gtk::Label,
    seek: gtk::Scale,
    tabs: RefCell<Vec<Tab>>,
    db: RefCell<Db>,
    player: Player,
    scan_tx: Sender<(i64, Vec<Track>)>,
    scan_rx: Receiver<(i64, Vec<Track>)>,
    /// Playlist id and row of the track being played.
    playing: Cell<Option<(i64, u32)>>,
    playing_track: Rc<Cell<i64>>,
    info: RefCell<String>,
    duration: Cell<f64>,
    paused: Cell<bool>,
    output: gtk::DropDown,
    shuffle: gtk::ToggleButton,
    /// Calls from the companion app.
    calls: Receiver<remote::Request>,
    /// Bumped on every playlist change so the app knows to reload.
    rev: Cell<u64>,
    error: RefCell<String>,
}

fn track_of(obj: &glib::Object) -> Arc<Track> {
    obj.downcast_ref::<glib::BoxedAnyObject>().unwrap().borrow::<Arc<Track>>().clone()
}

fn column(title: &str, width: i32, expand: bool, right: bool, text: impl Fn(&Track) -> String + 'static) -> gtk::ColumnViewColumn {
    let fac = gtk::SignalListItemFactory::new();
    fac.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let l = gtk::Label::new(None);
        l.set_xalign(if right { 1.0 } else { 0.0 });
        l.set_ellipsize(pango::EllipsizeMode::End);
        item.set_child(Some(&l));
    });
    fac.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let (Some(obj), Some(child)) = (item.item(), item.child()) else { return };
        child.downcast_ref::<gtk::Label>().unwrap().set_text(&text(&track_of(&obj)));
    });
    let c = gtk::ColumnViewColumn::new(Some(title), Some(fac));
    c.set_resizable(true);
    c.set_expand(expand);
    if width > 0 {
        c.set_fixed_width(width);
    }
    c
}

impl Ui {
    fn add_tab(self: &Rc<Self>, id: i64, name: &str, tracks: Vec<Track>) {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let items: Vec<glib::BoxedAnyObject> =
            tracks.into_iter().map(|t| glib::BoxedAnyObject::new(Arc::new(t))).collect();
        store.extend_from_slice(&items);
        let sel = gtk::MultiSelection::new(Some(store.clone()));
        let view = gtk::ColumnView::new(Some(sel.clone()));
        view.set_show_row_separators(false);
        view.set_reorderable(false);
        view.add_css_class("data-table");

        let playing = self.playing_track.clone();
        // Marks the track that is playing.
        view.append_column(&column("Playing", 70, false, false, move |t| {
            if t.id == playing.get() { "▶".into() } else { String::new() }
        }));
        view.append_column(&column("Artist", 0, true, false, |t| t.artist.clone()));
        view.append_column(&column("Year", 70, false, false, |t| t.year.chars().take(4).collect()));
        view.append_column(&column("Album", 0, true, false, |t| t.album.clone()));
        view.append_column(&column("Track", 70, false, true, |t| t.track_no.clone()));
        view.append_column(&column("Title", 0, true, false, |t| t.display_title()));
        view.append_column(&column("Duration", 90, false, true, |t| fmt_time(t.duration)));
        view.append_column(&column("Codec", 90, false, false, |t| t.codec.to_uppercase()));
        view.append_column(&column("Bits", 60, false, true, |t| if t.bits > 0 { t.bits.to_string() } else { String::new() }));
        view.append_column(&column("Hz", 100, false, true, |t| t.rate.to_string()));
        view.append_column(&column("Ch", 50, false, true, |t| t.channels.to_string()));

        let ui = self.clone();
        view.connect_activate(move |_, pos| ui.play_row(id, pos));

        let scroll = gtk::ScrolledWindow::builder().child(&view).vexpand(true).hexpand(true).build();
        self.notebook.append_page(&scroll, Some(&gtk::Label::new(Some(name))));
        self.tabs.borrow_mut().push(Tab { id, store, sel, page: scroll.upcast() });
    }

    fn current_tab(&self) -> Option<usize> {
        let page = self.notebook.nth_page(self.notebook.current_page())?;
        self.tabs.borrow().iter().position(|t| t.page == page)
    }

    fn sync_queue(&self, tab: &Tab) {
        let q: Vec<Arc<Track>> = (0..tab.store.n_items()).filter_map(|i| tab.store.item(i)).map(|o| track_of(&o)).collect();
        *self.player.queue.lock().unwrap() = q;
    }

    fn play_row(&self, playlist: i64, pos: u32) {
        let tabs = self.tabs.borrow();
        let Some(tab) = tabs.iter().find(|t| t.id == playlist) else { return };
        self.sync_queue(tab);
        self.playing.set(Some((playlist, pos)));
        self.player.send(Cmd::Play(pos as usize));
    }

    fn play(&self) {
        if self.paused.get() {
            return self.player.send(Cmd::TogglePause);
        }
        let Some(i) = self.current_tab() else { return };
        let (id, pos) = {
            let tabs = self.tabs.borrow();
            let sel = tabs[i].sel.selection();
            (tabs[i].id, if sel.is_empty() { 0 } else { sel.minimum() })
        };
        self.play_row(id, pos);
    }

    /// Redraw the playing marker on a row.
    fn refresh_row(&self, at: Option<(i64, u32)>) {
        let Some((playlist, pos)) = at else { return };
        let tabs = self.tabs.borrow();
        if let Some(tab) = tabs.iter().find(|t| t.id == playlist) {
            if pos < tab.store.n_items() {
                tab.store.items_changed(pos, 1, 1);
            }
        }
    }

    fn add_paths(&self, paths: Vec<PathBuf>) {
        let Some(i) = self.current_tab() else { return };
        let id = self.tabs.borrow()[i].id;
        crate::scan::spawn(paths, id, self.scan_tx.clone());
    }

    fn pick(self: &Rc<Self>, folders: bool) {
        let dialog = gtk::FileDialog::builder().title(if folders { "Add folder(s)" } else { "Add file(s)" }).modal(true).build();
        let ui = self.clone();
        let done = move |res: Result<gio::ListModel, glib::Error>| {
            let Ok(list) = res else { return };
            let paths = (0..list.n_items())
                .filter_map(|i| list.item(i).and_downcast::<gio::File>()?.path())
                .collect();
            ui.add_paths(paths);
        };
        if folders {
            dialog.select_multiple_folders(Some(&self.win), gio::Cancellable::NONE, done);
        } else {
            dialog.open_multiple(Some(&self.win), gio::Cancellable::NONE, done);
        }
    }

    fn new_playlist(self: &Rc<Self>) {
        let name = format!("Playlist {}", self.tabs.borrow().len() + 1);
        if let Ok(id) = self.db.borrow().create_playlist(&name) {
            self.add_tab(id, &name, Vec::new());
            self.changed();
            self.notebook.set_current_page(Some(self.notebook.n_pages() - 1));
        }
    }

    /// Ask for a new name for the current playlist.
    fn rename_playlist(self: &Rc<Self>) {
        let Some(i) = self.current_tab() else { return };
        let (id, page) = {
            let tabs = self.tabs.borrow();
            (tabs[i].id, tabs[i].page.clone())
        };
        let current = self.notebook.tab_label_text(&page).map(|s| s.to_string()).unwrap_or_default();
        let dialog = gtk::Window::builder()
            .title("Rename playlist")
            .transient_for(&self.win)
            .modal(true)
            .resizable(false)
            .default_width(360)
            .build();
        let entry = gtk::Entry::builder().text(current.as_str()).activates_default(true).hexpand(true).build();
        let ok = gtk::Button::with_label("Rename");
        ok.add_css_class("suggested-action");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
            m(&row, 12);
        }
        row.append(&entry);
        row.append(&ok);
        dialog.set_child(Some(&row));
        dialog.set_default_widget(Some(&ok));
        let (ui, d, e) = (self.clone(), dialog.clone(), entry.clone());
        ok.connect_clicked(move |_| {
            let name = e.text().trim().to_string();
            if !name.is_empty() && ui.db.borrow().rename_playlist(id, &name).is_ok() {
                ui.notebook.set_tab_label_text(&page, &name);
                ui.changed();
            }
            d.close();
        });
        dialog.present();
        entry.grab_focus();
    }

    fn remove_playlist(self: &Rc<Self>) {
        if let Some(i) = self.current_tab() {
            self.remove_playlist_at(i);
        }
    }

    fn remove_playlist_at(self: &Rc<Self>, i: usize) {
        self.changed();
        let tab = self.tabs.borrow_mut().remove(i);
        if self.playing.get().is_some_and(|(p, _)| p == tab.id) {
            self.player.send(Cmd::Stop);
        }
        let _ = self.db.borrow().delete_playlist(tab.id);
        self.notebook.remove_page(self.notebook.page_num(&tab.page));
        if self.tabs.borrow().is_empty() {
            self.new_playlist();
        }
    }

    fn remove_selected(&self, all: bool) {
        let Some(i) = self.current_tab() else { return };
        let rows = (!all).then(|| {
            let sel = self.tabs.borrow()[i].sel.selection();
            (0..sel.size() as u32).map(|n| sel.nth(n)).collect()
        });
        self.remove_rows(i, rows);
    }

    /// Remove the given rows (ascending) of a playlist, or all of them.
    fn remove_rows(&self, i: usize, rows: Option<Vec<u32>>) {
        self.changed();
        let tabs = self.tabs.borrow();
        let tab = &tabs[i];
        if let Some(rows) = rows {
            let ids: Vec<i64> = rows.iter().filter_map(|r| tab.store.item(*r)).map(|o| track_of(&o).id).collect();
            let _ = self.db.borrow_mut().remove_tracks(&ids);
            for r in rows.iter().rev() {
                tab.store.remove(*r);
            }
        } else {
            let _ = self.db.borrow().clear_playlist(tab.id);
            tab.store.remove_all();
        }
        if self.playing.get().is_some_and(|(p, _)| p == tab.id) {
            // Keep the engine's queue matching the rows; the current track plays on.
            self.sync_queue(tab);
        }
    }

    fn changed(&self) {
        self.rev.set(self.rev.get() + 1);
    }

    fn tab_index(&self, playlist: i64) -> Result<usize, String> {
        self.tabs.borrow().iter().position(|t| t.id == playlist).ok_or_else(|| "no such playlist".to_string())
    }

    /// Answer the companion app. Everything goes through the same paths as the menus, so the
    /// window always shows what the app did.
    fn remote(self: &Rc<Self>, call: Call) -> remote::Reply {
        let ok = Ok(json!({}));
        match call {
            Call::State => {
                let playing = self.playing.get();
                let track = playing.and_then(|(p, row)| {
                    let tabs = self.tabs.borrow();
                    tabs.iter().find(|t| t.id == p)?.store.item(row).map(|o| track_of(&o))
                });
                Ok(remote::state_json(&remote::Snapshot {
                    playing: playing.map(|(p, row)| (p, row as usize)),
                    track: track.as_deref(),
                    position: if playing.is_some() { self.seek.value() } else { 0.0 },
                    paused: self.paused.get(),
                    info: &self.info.borrow(),
                    dlna: self.output.selected() == 1,
                    shuffle: self.shuffle.is_active(),
                    rev: self.rev.get(),
                    error: &self.error.borrow(),
                }))
            }
            Call::Playlists => Ok(self
                .tabs
                .borrow()
                .iter()
                .map(|t| json!({ "id": t.id, "name": self.notebook.tab_label_text(&t.page).map(|s| s.to_string()).unwrap_or_default() }))
                .collect()),
            Call::Tracks(id) => {
                let tabs = self.tabs.borrow();
                let store = &tabs[self.tab_index(id)?].store;
                Ok((0..store.n_items()).filter_map(|i| store.item(i)).map(|o| remote::track_json(&track_of(&o))).collect())
            }
            Call::Create(name) => {
                let id = self.db.borrow().create_playlist(&name).map_err(|e| e.to_string())?;
                self.add_tab(id, &name, Vec::new());
                self.changed();
                Ok(json!({ "id": id }))
            }
            Call::Rename(id, name) => {
                let page = self.tabs.borrow()[self.tab_index(id)?].page.clone();
                self.db.borrow().rename_playlist(id, &name).map_err(|e| e.to_string())?;
                self.notebook.set_tab_label_text(&page, &name);
                self.changed();
                ok
            }
            Call::Delete(id) => {
                self.remove_playlist_at(self.tab_index(id)?);
                ok
            }
            Call::Add(id, paths) => {
                self.tab_index(id)?;
                crate::scan::spawn(paths, id, self.scan_tx.clone());
                ok
            }
            Call::Remove(id, ids) => {
                let i = self.tab_index(id)?;
                let rows: Vec<u32> = {
                    let tabs = self.tabs.borrow();
                    let store = &tabs[i].store;
                    (0..store.n_items()).filter(|r| store.item(*r).is_some_and(|o| ids.contains(&track_of(&o).id))).collect()
                };
                self.remove_rows(i, Some(rows));
                ok
            }
            Call::Clear(id) => {
                self.remove_rows(self.tab_index(id)?, None);
                ok
            }
            Call::Play(id, index) => {
                self.tab_index(id)?;
                self.error.borrow_mut().clear();
                self.play_row(id, index as u32);
                ok
            }
            Call::Pause => { self.player.send(Cmd::TogglePause); ok }
            Call::Stop => { self.player.send(Cmd::Stop); ok }
            Call::Next => { self.player.send(Cmd::Next); ok }
            Call::Prev => { self.player.send(Cmd::Prev); ok }
            Call::Seek(p) => { self.player.send(Cmd::Seek(p.clamp(0.0, self.duration.get()))); ok }
            // Setting the widgets sends the command, exactly as a click would.
            Call::Output(dlna) => { self.output.set_selected(dlna as u32); ok }
            Call::Shuffle(on) => { self.shuffle.set_active(on); ok }
        }
    }

    fn set_status(&self, pos: Option<f64>) {
        let text = match pos {
            Some(p) => {
                let state = if self.paused.get() { "Paused" } else { "Playing" };
                format!("{state} | {} | {} / {}", self.info.borrow(), fmt_time(p), fmt_time(self.duration.get()))
            }
            None => "Stopped".to_string(),
        };
        self.status.set_text(&text);
    }

    fn tick(self: &Rc<Self>) {
        while let Ok(req) = self.calls.try_recv() {
            let _ = req.reply.send(self.remote(req.call));
        }
        while let Ok((playlist, mut tracks)) = self.scan_rx.try_recv() {
            self.changed();
            let tabs = self.tabs.borrow();
            let Some(tab) = tabs.iter().find(|t| t.id == playlist) else { continue };
            if self.db.borrow_mut().add_tracks(playlist, &mut tracks).is_err() {
                continue;
            }
            let arcs: Vec<Arc<Track>> = tracks.into_iter().map(Arc::new).collect();
            if self.playing.get().is_some_and(|(p, _)| p == playlist) {
                self.player.queue.lock().unwrap().extend(arcs.iter().cloned());
            }
            let items: Vec<glib::BoxedAnyObject> = arcs.into_iter().map(glib::BoxedAnyObject::new).collect();
            tab.store.extend_from_slice(&items);
        }
        let mut last_pos = None;
        while let Ok(ev) = self.player.events.try_recv() {
            match ev {
                Event::TrackStarted(idx, info) => {
                    let track = self.player.queue.lock().unwrap().get(idx).cloned();
                    let old = self.playing.get();
                    let playlist = old.map(|(p, _)| p).unwrap_or(0);
                    self.playing.set(Some((playlist, idx as u32)));
                    if let Some(t) = track {
                        self.playing_track.set(t.id);
                        self.duration.set(t.duration);
                        self.seek.set_range(0.0, t.duration.max(1.0));
                        self.win.set_title(Some(&format!("{} - {} - barfoo", t.artist, t.display_title())));
                    }
                    *self.info.borrow_mut() = info;
                    self.error.borrow_mut().clear();
                    self.paused.set(false);
                    self.refresh_row(old);
                    self.refresh_row(self.playing.get());
                    last_pos = Some(0.0);
                }
                Event::Position(p) => last_pos = Some(p),
                Event::Paused(p) => self.paused.set(p),
                Event::Stopped => {
                    let old = self.playing.take();
                    self.playing_track.set(0);
                    self.paused.set(false);
                    self.refresh_row(old);
                    self.seek.set_value(0.0);
                    self.win.set_title(Some("barfoo"));
                    self.set_status(None);
                    last_pos = None;
                }
                Event::Output(name) => self.status.set_text(&format!("Stopped | output: {name}")),
                Event::Error(e) => {
                    eprintln!("barfoo: {e}");
                    self.status.set_text(&e);
                    *self.error.borrow_mut() = e;
                }
            }
        }
        if let Some(p) = last_pos {
            self.seek.set_value(p);
            self.set_status(Some(p));
        }
    }
}

fn build(app: &gtk::Application) {
    gtk::Window::set_default_icon_name(APP_ID);
    let db = Db::open().expect("open playlist database");
    let win = gtk::ApplicationWindow::builder()
        .application(app)
        .title("barfoo")
        .default_width(1200)
        .default_height(750)
        .show_menubar(true)
        .build();

    let menubar = gio::Menu::new();
    let menu = |title: &str, items: &[(&str, &str)]| {
        let m = gio::Menu::new();
        for (label, action) in items {
            m.append(Some(label), Some(action));
        }
        menubar.append_submenu(Some(title), &m);
    };
    menu("_File", &[
        ("Add _file(s)…", "app.add-files"),
        ("Add f_older(s)…", "app.add-folder"),
        ("_New playlist", "app.new-playlist"),
        ("Re_name playlist…", "app.rename-playlist"),
        ("_Remove playlist", "app.remove-playlist"),
        ("_Quit", "app.quit"),
    ]);
    menu("_Edit", &[("_Remove selected", "app.remove-selected"), ("_Clear playlist", "app.clear")]);
    app.set_menubar(Some(&menubar));

    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    toolbar.set_margin_start(4);
    toolbar.set_margin_end(4);
    for (icon, action) in [
        ("media-playback-stop-symbolic", "app.stop"),
        ("media-playback-start-symbolic", "app.play"),
        ("media-playback-pause-symbolic", "app.pause"),
        ("media-skip-backward-symbolic", "app.prev"),
        ("media-skip-forward-symbolic", "app.next"),
    ] {
        let b = gtk::Button::from_icon_name(icon);
        b.set_has_frame(false);
        b.set_action_name(Some(action));
        toolbar.append(&b);
    }
    let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 1.0);
    seek.set_hexpand(true);
    seek.set_draw_value(false);
    toolbar.append(&seek);

    let shuffle = gtk::ToggleButton::new();
    shuffle.set_icon_name("media-playlist-shuffle-symbolic");
    shuffle.set_has_frame(false);
    shuffle.set_tooltip_text(Some("Play in random order"));
    toolbar.append(&shuffle);

    let output = gtk::DropDown::from_strings(&["HDMI", "DLNA amp"]);
    output.set_tooltip_text(Some("Output"));
    output.set_valign(gtk::Align::Center);
    output.set_selected(if std::env::var("BARFOO_OUTPUT").is_ok_and(|v| v == "dlna") { 1 } else { 0 });
    toolbar.append(&output);

    // Breathing room inside playlist cells and their headers.
    let css = gtk::CssProvider::new();
    css.load_from_string("columnview listview row cell { padding: 3px 10px; } columnview header button { padding-left: 10px; padding-right: 10px; }");
    gtk::style_context_add_provider_for_display(&gtk::prelude::WidgetExt::display(&win), &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

    let notebook = gtk::Notebook::new();
    notebook.set_scrollable(true);
    notebook.set_vexpand(true);

    let status = gtk::Label::new(Some("Stopped"));
    status.set_xalign(0.0);
    status.set_margin_start(6);
    status.set_margin_top(2);
    status.set_margin_bottom(2);
    status.set_ellipsize(pango::EllipsizeMode::End);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&toolbar);
    root.append(&notebook);
    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    root.append(&status);
    win.set_child(Some(&root));

    let (scan_tx, scan_rx) = channel();
    let ui = Rc::new(Ui {
        win: win.clone(),
        notebook,
        status,
        seek: seek.clone(),
        tabs: RefCell::new(Vec::new()),
        db: RefCell::new(db),
        player: Player::new(crate::config::device(), crate::config::BUFFER_MS),
        scan_tx,
        scan_rx,
        playing: Cell::new(None),
        playing_track: Rc::new(Cell::new(0)),
        info: RefCell::new(String::new()),
        duration: Cell::new(0.0),
        paused: Cell::new(false),
        output: output.clone(),
        shuffle: shuffle.clone(),
        calls: remote::start(),
        rev: Cell::new(1),
        error: RefCell::new(String::new()),
    });

    let mut lists = ui.db.borrow().playlists().unwrap_or_default();
    if lists.is_empty() {
        if let Ok(id) = ui.db.borrow().create_playlist("Default") {
            lists.push((id, "Default".into()));
        }
    }
    for (id, name) in lists {
        let tracks = ui.db.borrow().tracks(id).unwrap_or_default();
        ui.add_tab(id, &name, tracks);
    }

    let action = |name: &str, accel: &[&str], f: Box<dyn Fn(&Rc<Ui>)>| {
        let a = gio::SimpleAction::new(name, None);
        let ui = ui.clone();
        a.connect_activate(move |_, _| f(&ui));
        app.add_action(&a);
        app.set_accels_for_action(&format!("app.{name}"), accel);
    };
    action("add-files", &["<Ctrl>o"], Box::new(|ui| ui.pick(false)));
    action("add-folder", &["<Ctrl><Shift>o"], Box::new(|ui| ui.pick(true)));
    action("new-playlist", &["<Ctrl>n"], Box::new(|ui| ui.new_playlist()));
    action("rename-playlist", &["F2"], Box::new(|ui| ui.rename_playlist()));
    action("remove-playlist", &["<Ctrl>w"], Box::new(|ui| ui.remove_playlist()));
    action("quit", &["<Ctrl>q"], Box::new(|ui| ui.win.close()));
    action("remove-selected", &["Delete"], Box::new(|ui| ui.remove_selected(false)));
    action("clear", &[], Box::new(|ui| ui.remove_selected(true)));
    action("play", &[], Box::new(|ui| ui.play()));
    action("pause", &[], Box::new(|ui| ui.player.send(Cmd::TogglePause)));
    action("stop", &[], Box::new(|ui| ui.player.send(Cmd::Stop)));
    action("prev", &[], Box::new(|ui| ui.player.send(Cmd::Prev)));
    action("next", &[], Box::new(|ui| ui.player.send(Cmd::Next)));
    let u = ui.clone();
    output.connect_selected_notify(move |d| u.player.send(Cmd::Output(d.selected() == 1)));
    let u = ui.clone();
    shuffle.connect_toggled(move |b| u.player.send(Cmd::Shuffle(b.is_active())));

    let u = ui.clone();
    seek.connect_change_value(move |_, _, v| {
        if u.playing.get().is_some() {
            u.player.send(Cmd::Seek(v.clamp(0.0, u.duration.get())));
        }
        glib::Propagation::Proceed
    });

    let u = ui.clone();
    glib::timeout_add_local(Duration::from_millis(50), move || {
        u.tick();
        glib::ControlFlow::Continue
    });

    win.present();
}

const APP_ID: &str = "org.barfoo.Player";
const ICON: &str = include_str!("../assets/barfoo.svg");

/// Put the icon and a launcher entry where the desktop looks for them. On Wayland a window's
/// icon comes from the launcher entry matching its application id, so this is what makes the
/// walrus show up in the task bar and window list.
fn install_desktop_entry() {
    let data = crate::config::data_dir();
    let Some(share) = data.parent() else { return };
    let icon_dir = share.join("icons/hicolor/scalable/apps");
    let icon = icon_dir.join(format!("{APP_ID}.svg"));
    if std::fs::read_to_string(&icon).ok().as_deref() != Some(ICON) {
        let _ = std::fs::create_dir_all(&icon_dir);
        let _ = std::fs::write(&icon, ICON);
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=barfoo\nComment=Bit-perfect audio player\nExec=\"{}\"\nIcon={APP_ID}\nCategories=AudioVideo;Audio;Player;\nStartupWMClass={APP_ID}\n",
        exe.display()
    );
    let apps = share.join("applications");
    let path = apps.join(format!("{APP_ID}.desktop"));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(entry.as_str()) {
        let _ = std::fs::create_dir_all(&apps);
        let _ = std::fs::write(&path, entry);
    }
}

pub fn run() {
    install_desktop_entry();
    let app = gtk::Application::builder().application_id(APP_ID).build();
    app.connect_activate(build);
    app.run_with_args::<&str>(&[]);
}
