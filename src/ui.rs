//! GTK4 interface in the DeaDBeeF / foobar2000 mould: menu bar, transport row with seek bar,
//! tabbed playlists with columns, status bar.

use crate::db::Db;
use crate::engine::{Cmd, Event, Gain, Out, Player};
use crate::remote::{self, Call};
use serde_json::json;
use crate::track::{fmt_time, Track};
use gtk::prelude::*;
use gtk::{gdk, gio, glib, pango};
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

mod actions;
mod search;
mod dialogs;

/// Called on a right-click in a playlist row: row, widget clicked, position within it.
type MenuFn = Rc<dyn Fn(u32, &gtk::Widget, f64, f64)>;

#[derive(Clone, Copy)]
enum Sorting {
    By(crate::sort::Key, bool),
    Randomize,
    Reverse,
}

/// Column title → sort key, for header clicks.
fn column_key(title: &str) -> Option<crate::sort::Key> {
    use crate::sort::Key;
    Some(match title {
        "Artist" => Key::Artist,
        "Year" => Key::Year,
        "Album" => Key::Album,
        "Track" => Key::TrackNumber,
        "Title" => Key::Title,
        "Duration" => Key::Duration,
        "Codec" => Key::Codec,
        "Bits" => Key::Bits,
        "Hz" => Key::Rate,
        "Ch" => Key::Channels,
        _ => return None,
    })
}

struct Tab {
    id: i64,
    store: gio::ListStore,
    sel: gtk::MultiSelection,
    page: gtk::Widget,
    view: gtk::ColumnView,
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
    /// The amp's volume and mute (DLNA output only).
    volume: gtk::Scale,
    mute: gtk::ToggleButton,
    /// Set while the widgets are updated from the amp, so they don't send it back.
    volume_sync: Cell<bool>,
    amp_volume: Cell<Option<(u32, bool)>>,
    /// When the user last moved the volume or pressed mute: the amp's reports are held off
    /// for a moment after, so an answer still on its way can't pull the controls back.
    volume_touched: Cell<Option<std::time::Instant>>,
    shuffle: gtk::ToggleButton,
    /// Calls from the companion app.
    calls: Receiver<remote::Request>,
    /// Bumped on every playlist change so the app knows to reload.
    rev: Cell<u64>,
    error: RefCell<String>,
    /// Playlists whose remembered scroll position hasn't been put back yet (a tab gets its
    /// size only once shown); they are left out when positions are saved.
    unscrolled: RefCell<std::collections::HashSet<i64>>,
    /// Playlist mode "Read only": nothing that changes existing files is offered.
    read_only: Cell<bool>,
}

fn track_of(obj: &glib::Object) -> Arc<Track> {
    obj.downcast_ref::<glib::BoxedAnyObject>().unwrap().borrow::<Arc<Track>>().clone()
}

fn column(title: &str, width: i32, expand: bool, right: bool, menu: &MenuFn, text: impl Fn(&Track) -> String + 'static) -> gtk::ColumnViewColumn {
    let fac = gtk::SignalListItemFactory::new();
    let menu = menu.clone();
    fac.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let l = gtk::Label::new(None);
        l.set_xalign(if right { 1.0 } else { 0.0 });
        l.set_ellipsize(pango::EllipsizeMode::End);
        l.set_hexpand(true);
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        let (weak, menu) = (item.downgrade(), menu.clone());
        click.connect_pressed(move |g, _, x, y| {
            if let (Some(item), Some(w)) = (weak.upgrade(), g.widget()) {
                g.set_state(gtk::EventSequenceState::Claimed);
                menu(item.position(), &w, x, y);
            }
        });
        l.add_controller(click);
        item.set_child(Some(&l));
    });
    fac.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let (Some(obj), Some(child)) = (item.item(), item.child()) else { return };
        child.downcast_ref::<gtk::Label>().unwrap().set_text(&text(&track_of(&obj)));
    });
    let c = gtk::ColumnViewColumn::new(Some(title), Some(fac));
    c.set_resizable(true);
    // A sorter makes the header clickable; barfoo reorders the rows itself when it changes.
    c.set_sorter(Some(&gtk::CustomSorter::new(|_, _| gtk::Ordering::Equal)));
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
        // Drag with the left button over rows to select several at once.
        view.set_enable_rubberband(true);
        view.add_css_class("data-table");

        let weak = Rc::downgrade(self);
        let menu: MenuFn = Rc::new(move |pos, w, x, y| {
            if let Some(ui) = weak.upgrade() {
                ui.context_menu(id, pos, w, x, y);
            }
        });
        let m = &menu;
        view.append_column(&column("Artist", 0, true, false, m, |t| t.artist.clone()));
        view.append_column(&column("Year", 70, false, false, m, |t| t.year.chars().take(4).collect()));
        view.append_column(&column("Album", 0, true, false, m, |t| t.album.clone()));
        view.append_column(&column("Track", 70, false, true, m, |t| t.track_no.clone()));
        view.append_column(&column("Title", 0, true, false, m, |t| t.display_title()));
        view.append_column(&column("Duration", 90, false, true, m, |t| fmt_time(t.duration)));
        view.append_column(&column("Codec", 90, false, false, m, |t| t.codec.to_uppercase()));
        view.append_column(&column("Bits", 60, false, true, m, |t| if t.bits > 0 { t.bits.to_string() } else { String::new() }));
        view.append_column(&column("Hz", 100, false, true, m, |t| t.rate.to_string()));
        view.append_column(&column("Ch", 50, false, true, m, |t| t.channels.to_string()));

        let ui = self.clone();
        view.connect_activate(move |_, pos| ui.play_row(id, pos));
        // Click a column heading to sort by it; click again to reverse.
        if let Some(sorter) = view.sorter() {
            let weak = Rc::downgrade(self);
            sorter.connect_changed(move |s, _| {
                let Some(ui) = weak.upgrade() else { return };
                let Some(cvs) = s.downcast_ref::<gtk::ColumnViewSorter>() else { return };
                let Some(col) = cvs.primary_sort_column() else { return };
                let Some(key) = col.title().and_then(|t| column_key(&t)) else { return };
                let descending = cvs.primary_sort_order() == gtk::SortType::Descending;
                ui.sort_playlist(id, Sorting::By(key, descending), false);
            });
        }

        let scroll = gtk::ScrolledWindow::builder().child(&view).vexpand(true).hexpand(true).build();
        // Files and folders dropped from the file manager are added to this playlist.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        drop.connect_drop(move |_, value, _, _| {
            let (Some(ui), Ok(list)) = (weak.upgrade(), value.get::<gdk::FileList>()) else { return false };
            let paths: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
            if paths.is_empty() {
                return false;
            }
            crate::scan::spawn(paths, id, ui.scan_tx.clone());
            true
        });
        scroll.add_controller(drop);
        // Right-click in the empty part of the list, or on the tab: the playlist's own menu.
        let label = gtk::Label::new(Some(name));
        for w in [scroll.upcast_ref::<gtk::Widget>(), label.upcast_ref()] {
            let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
            let weak = Rc::downgrade(self);
            click.connect_pressed(move |g, _, x, y| {
                let (Some(ui), Some(w)) = (weak.upgrade(), g.widget()) else { return };
                g.set_state(gtk::EventSequenceState::Claimed);
                ui.playlist_menu(id, &w, x, y);
            });
            w.add_controller(click);
        }
        self.notebook.append_page(&scroll, Some(&label));
        self.tabs.borrow_mut().push(Tab { id, store, sel, page: scroll.upcast(), view: view.clone() });
    }

    fn scroller(tab: &Tab) -> Option<gtk::Adjustment> {
        tab.page.downcast_ref::<gtk::ScrolledWindow>().map(|s| s.vadjustment())
    }

    /// Carry on with the track that was playing when barfoo last closed, from where it was
    /// (paused if it was paused).
    fn resume(&self) {
        let Some(saved) = self.db.borrow().setting("ui.resume") else { return };
        let parts: Vec<&str> = saved.split(':').collect();
        let [playlist, row, id, pos, paused] = parts[..] else { return };
        let (Ok(playlist), Ok(row), Ok(id), Ok(pos)) = (playlist.parse::<i64>(), row.parse::<u32>(), id.parse::<i64>(), pos.parse::<f64>()) else { return };
        // The row the track is on now (rows may have moved since).
        let row = {
            let tabs = self.tabs.borrow();
            let Some(tab) = tabs.iter().find(|t| t.id == playlist) else { return };
            let at = |r: u32| tab.store.item(r).map(|o| track_of(&o).id);
            if at(row) == Some(id) {
                row
            } else {
                match (0..tab.store.n_items()).find(|&r| at(r) == Some(id)) {
                    Some(r) => r,
                    None => return,
                }
            }
        };
        self.reveal(playlist, &[row]);
        self.play_row(playlist, row);
        if pos > 1.0 {
            self.player.send(Cmd::Seek(pos));
        }
        if paused == "1" {
            self.player.send(Cmd::TogglePause);
        }
    }

    /// Remember the current tab and how far down each playlist is scrolled.
    fn save_view(&self) {
        let db = self.db.borrow();
        // What is playing and where, to carry on from at the next start ("" when stopped).
        let resume = match self.playing.get() {
            Some((playlist, row)) => {
                let id = self.tabs.borrow().iter().find(|t| t.id == playlist).and_then(|t| t.store.item(row)).map(|o| track_of(&o).id).unwrap_or(0);
                format!("{playlist}:{row}:{id}:{:.1}:{}", self.seek.value(), self.paused.get() as u8)
            }
            None => String::new(),
        };
        if db.setting("ui.resume").as_deref() != Some(resume.as_str()) {
            db.set_setting("ui.resume", &resume);
        }
        if let Some(i) = self.current_tab() {
            let id = self.tabs.borrow()[i].id.to_string();
            if db.setting("ui.page").as_deref() != Some(id.as_str()) {
                db.set_setting("ui.page", &id);
            }
        }
        for tab in self.tabs.borrow().iter() {
            if self.unscrolled.borrow().contains(&tab.id) {
                continue;
            }
            if let Some(adj) = Self::scroller(tab) {
                let key = format!("ui.scroll.{}", tab.id);
                let v = format!("{:.0}", adj.value());
                if db.setting(&key).as_deref() != Some(v.as_str()) {
                    db.set_setting(&key, &v);
                }
            }
        }
    }

    /// Scroll each playlist back to where it was. The lists are sized lazily, so this waits
    /// until a list is tall enough to hold the position (or gives up after a few seconds).
    fn restore_scroll(self: &Rc<Self>) {
        let ids: Vec<i64> = self.tabs.borrow().iter().map(|t| t.id).collect();
        self.unscrolled.borrow_mut().extend(ids);
        if let Some(i) = self.current_tab() {
            let id = self.tabs.borrow()[i].id;
            self.restore_tab_scroll(id);
        }
        let weak = Rc::downgrade(self);
        self.notebook.connect_switch_page(move |_, page, _| {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.tabs.borrow().iter().find(|t| t.page == *page).map(|t| t.id);
            if let Some(id) = id {
                ui.restore_tab_scroll(id);
            }
        });
    }

    fn restore_tab_scroll(self: &Rc<Self>, id: i64) {
        if !self.unscrolled.borrow_mut().remove(&id) {
            return;
        }
        {
            let tabs = self.tabs.borrow();
            let Some(tab) = tabs.iter().find(|t| t.id == id) else { return };
            let Some(target) = self.db.borrow().setting(&format!("ui.scroll.{}", tab.id)).and_then(|v| v.parse::<f64>().ok()) else { return };
            let Some(adj) = Self::scroller(tab) else { return };
            if target <= 0.0 {
                return;
            }
            let tries = Rc::new(Cell::new(0));
            glib::timeout_add_local(Duration::from_millis(100), move || {
                tries.set(tries.get() + 1);
                if adj.upper() - adj.page_size() >= target || tries.get() > 50 {
                    adj.set_value(target.min(adj.upper() - adj.page_size()));
                    return glib::ControlFlow::Break;
                }
                // Asking for the position makes the list lay out further down.
                adj.set_value(target.min(adj.upper() - adj.page_size()));
                glib::ControlFlow::Continue
            });
        }
    }

    /// Right-click on a row: make sure it is part of the selection, then offer the actions.
    fn context_menu(&self, playlist: i64, pos: u32, widget: &gtk::Widget, x: f64, y: f64) {
        if let Some(tab) = self.tabs.borrow().iter().find(|t| t.id == playlist) {
            if !tab.sel.is_selected(pos) {
                tab.sel.select_item(pos, true);
            }
        }
        let menu = context_model(self.read_only.get());
        // Grey out what the selection can't take, as foobar2000 does.
        let sel = self.selected();
        let writable = sel.iter().filter(|t| crate::tags::writable(t)).count();
        let taggable = sel.iter().filter(|t| crate::tags::taggable(t)).count();
        let plain = sel.iter().filter(|t| t.subtrack == 0 && !t.path.to_lowercase().ends_with(".cue")).count();
        let enable = |name: &str, on: bool| {
            if let Some(a) = self.win.application().and_then(|app| app.lookup_action(name)).and_downcast::<gio::SimpleAction>() {
                a.set_enabled(on);
            }
        };
        let has_ext = |e: &[&str]| sel.iter().any(|t| crate::tags::writable(t) && e.contains(&crate::tags::ext(&t.path).as_str()));
        enable("optimize-mp4", has_ext(&["m4a", "mp4"]));
        enable("rebuild-mp3", has_ext(&["mp3"]));
        // Changing the file itself needs a file; tags and ReplayGain also work for disc-image
        // tracks, through the XML beside the image.
        for a in ["optimize", "minimize", "rewrite-tags", "remove-tags", "sanitize", "remove-pictures"] {
            enable(a, writable > 0);
        }
        for a in ["rg-remove", "auto-track", "format-fields", "fill-values", "properties", "rg-tracks", "rg-tags", "rg-folders"] {
            enable(a, taggable > 0);
        }
        enable("rg-album", taggable > 1);
        for a in ["fo-move", "fo-copy", "fo-rename", "fo-link", "file-ops"] {
            enable(a, plain > 0);
        }
        if self.read_only.get() {
            self.apply_mode();
        }
        // Nested: submenus open beside the menu, as on the desktop, and each is sized to its own
        // items (the default sliding style squeezed the top level into a scrolled box).
        let pop = gtk::PopoverMenu::from_model_full(&menu, gtk::PopoverMenuFlags::NESTED);
        // Anchored to the whole playlist area, so the menu has the window's room to open in.
        let anchor: gtk::Widget = self.notebook.clone().upcast();
        let at = widget.compute_point(&anchor, &gtk::graphene::Point::new(x as f32, y as f32)).unwrap_or(gtk::graphene::Point::new(x as f32, y as f32));
        pop.set_parent(&anchor);
        pop.set_has_arrow(false);
        pop.set_position(gtk::PositionType::Bottom);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(at.x() as i32, at.y() as i32, 1, 1)));
        pop.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        pop.popup();
    }

    /// Playlist entries for files that are gone.
    fn remove_paths(&self, paths: &std::collections::HashSet<String>) {
        let tabs = self.tabs.borrow();
        for tab in tabs.iter() {
            let mut changed = false;
            for i in (0..tab.store.n_items()).rev() {
                if tab.store.item(i).is_some_and(|o| paths.contains(&track_of(&o).path)) {
                    tab.store.remove(i);
                    changed = true;
                }
            }
            if changed && self.playing.get().is_some_and(|(p, _)| p == tab.id) {
                self.sync_queue(tab);
            }
        }
        self.changed();
    }

    /// Fresh information read back from a file after it was changed.
    fn apply_reprobe(&self, path: &str, fresh: &[Track]) {
        // Saved playlists too, each row by its track (disc images have one per track).
        for new in fresh {
            let _ = self.db.borrow().update_meta(new);
        }
        self.update_tracks(|t| {
            if t.path != path {
                return None;
            }
            let new = fresh.iter().find(|n| n.subtrack == t.subtrack)?;
            Some(Track {
                title: new.title.clone(),
                artist: new.artist.clone(),
                album: new.album.clone(),
                track_no: new.track_no.clone(),
                year: new.year.clone(),
                disc: new.disc.clone(),
                album_artist: new.album_artist.clone(),
                ..t.clone()
            })
        });
    }

    /// Enable or disable the commands that change existing files, by the playlist mode (so
    /// their keyboard shortcuts follow it too).
    fn apply_mode(&self) {
        let Some(app) = self.win.application() else { return };
        for name in WRITE_ACTIONS {
            if let Some(a) = app.lookup_action(name).and_downcast::<gio::SimpleAction>() {
                a.set_enabled(!self.read_only.get());
            }
        }
    }

    /// Right-click on a playlist tab or empty playlist space: make that playlist current and
    /// offer the playlist commands.
    fn playlist_menu(&self, playlist: i64, widget: &gtk::Widget, x: f64, y: f64) {
        let page = self.tabs.borrow().iter().find(|t| t.id == playlist).map(|t| t.page.clone());
        if let Some(page) = page {
            self.notebook.set_current_page(self.notebook.page_num(&page));
        }
        let menu = gio::Menu::new();
        let lists = gio::Menu::new();
        lists.append(Some("New playlist"), Some("app.new-playlist"));
        lists.append(Some("Rename playlist…"), Some("app.rename-playlist"));
        lists.append(Some("Remove playlist"), Some("app.remove-playlist"));
        lists.append(Some("Search…"), Some("app.search"));
        lists.append_submenu(Some("Sort"), &sort_menu());
        menu.append_section(None, &lists);
        let add = gio::Menu::new();
        add.append(Some("Add file(s)…"), Some("app.add-files"));
        add.append(Some("Add folder(s)…"), Some("app.add-folder"));
        add.append(Some("Clear playlist"), Some("app.clear"));
        menu.append_section(None, &add);
        let pop = gtk::PopoverMenu::from_model_full(&menu, gtk::PopoverMenuFlags::NESTED);
        // Anchored to the playlist area, not the small tab label, so it isn't squeezed.
        let anchor: gtk::Widget = self.notebook.clone().upcast();
        let at = widget.compute_point(&anchor, &gtk::graphene::Point::new(x as f32, y as f32)).unwrap_or(gtk::graphene::Point::new(x as f32, y as f32));
        pop.set_parent(&anchor);
        pop.set_has_arrow(false);
        pop.set_position(gtk::PositionType::Bottom);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(at.x() as i32, at.y() as i32, 1, 1)));
        pop.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        pop.popup();
    }

    /// Show a playlist with these rows selected, the first scrolled into view.
    fn reveal(&self, playlist: i64, rows: &[u32]) {
        let tabs = self.tabs.borrow();
        let Some(tab) = tabs.iter().find(|t| t.id == playlist) else { return };
        self.notebook.set_current_page(self.notebook.page_num(&tab.page));
        tab.sel.unselect_all();
        for &r in rows {
            tab.sel.select_item(r, false);
        }
        if let Some(&first) = rows.first() {
            tab.view.scroll_to(first, None::<&gtk::ColumnViewColumn>, gtk::ListScrollFlags::FOCUS, None);
        }
    }

    /// Change a tab's title in place (replacing the label would lose its right-click menu).
    fn set_tab_title(&self, page: &gtk::Widget, name: &str) {
        match self.notebook.tab_label(page).and_downcast::<gtk::Label>() {
            Some(l) => l.set_text(name),
            None => self.notebook.set_tab_label_text(page, name),
        }
    }

    /// The selected rows of the current playlist, in order.
    fn selected(&self) -> Vec<Arc<Track>> {
        let Some(i) = self.current_tab() else { return vec![] };
        let tabs = self.tabs.borrow();
        let tab = &tabs[i];
        let sel = tab.sel.selection();
        (0..sel.size() as u32).filter_map(|n| tab.store.item(sel.nth(n))).map(|o| track_of(&o)).collect()
    }

    /// Replace playlist entries in every tab: `f` returns the new entry for the ones that
    /// change. Keeps the player's queue in step.
    fn update_tracks(&self, f: impl Fn(&Track) -> Option<Track>) {
        let tabs = self.tabs.borrow();
        for tab in tabs.iter() {
            let mut changed = false;
            for i in 0..tab.store.n_items() {
                let Some(obj) = tab.store.item(i) else { continue };
                if let Some(t) = f(&track_of(&obj)) {
                    tab.store.splice(i, 1, &[glib::BoxedAnyObject::new(Arc::new(t))]);
                    changed = true;
                }
            }
            if changed && self.playing.get().is_some_and(|(p, _)| p == tab.id) {
                self.sync_queue(tab);
            }
        }
        self.changed();
    }

    fn current_tab(&self) -> Option<usize> {
        let page = self.notebook.nth_page(self.notebook.current_page())?;
        self.tabs.borrow().iter().position(|t| t.page == page)
    }

    fn sync_queue(&self, tab: &Tab) {
        let q: Vec<Arc<Track>> = (0..tab.store.n_items()).filter_map(|i| tab.store.item(i)).map(|o| track_of(&o)).collect();
        // If the playing track moved (rows removed above it, a sort), tell the player where
        // it is now so "next" carries on from the right place.
        let playing = self.playing_track.get();
        let moved = if self.playing.get().is_some_and(|(p, _)| p == tab.id) && playing != 0 {
            q.iter().position(|t| t.id == playing)
        } else {
            None
        };
        *self.player.queue.lock().unwrap() = q;
        if let Some(i) = moved {
            self.playing.set(Some((tab.id, i as u32)));
            self.player.send(Cmd::Current(i));
        }
    }

    /// Reorder a playlist: by a key, shuffled or reversed. With `only_selection` and more than
    /// one row selected, only those rows are reordered, within the places they hold (as
    /// foobar2000 does). The new order is saved.
    fn sort_playlist(&self, playlist: i64, how: Sorting, only_selection: bool) {
        let tabs = self.tabs.borrow();
        let Some(tab) = tabs.iter().find(|t| t.id == playlist) else { return };
        let n = tab.store.n_items();
        let mut rows: Vec<Arc<Track>> = (0..n).filter_map(|i| tab.store.item(i)).map(|o| track_of(&o)).collect();
        let sel = tab.sel.selection();
        let places: Vec<usize> = if only_selection && sel.size() > 1 {
            (0..sel.size() as u32).map(|k| sel.nth(k) as usize).collect()
        } else {
            (0..rows.len()).collect()
        };
        let mut chosen: Vec<Arc<Track>> = places.iter().map(|&i| rows[i].clone()).collect();
        match how {
            Sorting::By(key, descending) => chosen.sort_by(|a, b| {
                let o = crate::sort::compare(key, a, b);
                if descending { o.reverse() } else { o }
            }),
            Sorting::Randomize => crate::sort::shuffle(&mut chosen),
            Sorting::Reverse => chosen.reverse(),
        }
        for (&i, t) in places.iter().zip(chosen) {
            rows[i] = t;
        }
        let items: Vec<glib::BoxedAnyObject> = rows.iter().cloned().map(glib::BoxedAnyObject::new).collect();
        tab.store.splice(0, n, &items);
        let _ = self.db.borrow_mut().set_order(&rows.iter().map(|t| t.id).collect::<Vec<_>>());
        if self.playing.get().is_some_and(|(p, _)| p == playlist) {
            self.sync_queue(tab);
        }
        self.changed();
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
                ui.set_tab_title(&page, &name);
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
                    output: Out::ALL[(self.output.selected() as usize).min(2)],
                    volume: self.amp_volume.get(),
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
                self.set_tab_title(&page, &name);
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
            Call::Output(o) => { self.output.set_selected(Out::ALL.iter().position(|x| *x == o).unwrap_or(0) as u32); ok }
            Call::Shuffle(on) => { self.shuffle.set_active(on); ok }
            Call::Volume(level, muted) => {
                if let Some(v) = level {
                    self.player.send(Cmd::Volume(v.min(100)));
                }
                if let Some(m) = muted {
                    self.player.send(Cmd::Mute(m));
                }
                ok
            }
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
                Event::Volume(v, m) => {
                    self.amp_volume.set(Some((v, m)));
                    if self.volume_touched.get().is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                        continue;
                    }
                    self.volume_sync.set(true);
                    self.volume.set_value(v as f64);
                    self.volume.set_tooltip_text(Some(&format!("Amp volume: {v}")));
                    self.mute.set_active(m);
                    self.mute.set_icon_name(if m { "audio-volume-muted-symbolic" } else { "audio-volume-high-symbolic" });
                    self.volume_sync.set(false);
                }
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

/// The right-click menu, laid out as foobar2000's file commands.
/// foobar2000's Sort commands. With several rows selected they reorder only those.
fn sort_menu() -> gio::Menu {
    let m = gio::Menu::new();
    for (label, action) in [
        // Album artist, year, file path, album (with its format), disc, track.
        ("Default", "app.sort-artist-year"),
        ("Sort by artist", "app.sort-artist"),
        ("Sort by album", "app.sort-album"),
        ("Sort by track number", "app.sort-track"),
        ("Sort by title", "app.sort-title"),
        ("Sort by file path", "app.sort-path"),
        ("Randomize", "app.sort-random"),
        ("Reverse", "app.sort-reverse"),
    ] {
        m.append(Some(label), Some(action));
    }
    m
}

/// Commands that change existing files: hidden and disabled in read-only mode.
const WRITE_ACTIONS: &[&str] = &[
    "fo-move", "fo-rename", "fo-link", "delete-files", "file-ops", "rg-tracks", "rg-album", "rg-tags", "rg-folders",
    "rg-remove", "auto-track", "format-fields", "fill-values", "optimize", "minimize", "rewrite-tags", "remove-tags",
    "sanitize", "optimize-mp4", "rebuild-mp3", "remove-pictures", "fo-copy", "reload-info",
];

fn context_model(read_only: bool) -> gio::Menu {
    let menu = gio::Menu::new();
    let section = |items: &[(&str, &str)]| {
        let m = gio::Menu::new();
        for (label, action) in items {
            m.append(Some(label), Some(action));
        }
        m
    };
    let top = section(&[("New playlist", "app.new-playlist")]);
    top.append_submenu(Some("Sort"), &sort_menu());
    menu.append_section(None, &top);
    menu.append_section(None, &section(&[
        ("Send to playlist…", "app.send-to-playlist"),
        ("Remove from playlist", "app.remove-selected"),
        ("Open containing folder", "app.open-folder"),
        ("Properties", "app.properties"),
        ("Convert…", "app.convert"),
    ]));
    let groups = gio::Menu::new();
    let sub = |label: &str, sections: &[&[(&str, &str)]]| {
        let m = gio::Menu::new();
        for s in sections {
            m.append_section(None, &section(s));
        }
        groups.append_submenu(Some(label), &m);
    };
    if read_only {
        // Read only: no File Operations, ReplayGain, Tagging or Utilities at all.
        return menu;
    }
    sub("File Operations", &[
        &[("Move to…", "app.fo-move"), ("Copy to…", "app.fo-copy"), ("Rename to…", "app.fo-rename"), ("Link to…", "app.fo-link")],
        &[("Delete file(s)…", "app.delete-files")],
    ]);
    sub("ReplayGain", &[&[
        ("Scan per-file track gain", "app.rg-tracks"),
        ("Scan as a single album", "app.rg-album"),
        ("Scan as albums (by tags)", "app.rg-tags"),
        ("Scan as albums (by folders)", "app.rg-folders"),
        ("Remove ReplayGain information from files", "app.rg-remove"),
    ]]);
    sub("Tagging", &[&[
        ("Auto track number", "app.auto-track"),
        ("Format from other fields…", "app.format-fields"),
        ("Automatically fill values…", "app.fill-values"),
    ]]);
    sub("Utilities", &[
        &[("Optimize file layout", "app.optimize"), ("Optimize file layout + minimize file size", "app.minimize")],
        &[
            ("Rewrite file tags", "app.rewrite-tags"),
            ("Remove tags from file(s)…", "app.remove-tags"),
            ("Reload info from file(s)", "app.reload-info"),
            ("Sanitize tags…", "app.sanitize"),
            ("Copy name(s)", "app.copy-names"),
        ],
        &[
            ("Optimize MP4 layout", "app.optimize-mp4"),
            ("Rebuild MP3 stream", "app.rebuild-mp3"),
            ("Remove all pictures…", "app.remove-pictures"),
        ],
    ]);
    menu.append_section(None, &groups);
    menu
}

fn build(app: &gtk::Application) {
    gtk::Window::set_default_icon_name(APP_ID);
    let db = Db::open().expect("open playlist database");
    let win = gtk::ApplicationWindow::builder()
        .application(app)
        .title("barfoo")
        .default_width(1200)
        .default_height(750)
        .show_menubar(false)
        .build();


    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    toolbar.set_margin_start(4);
    toolbar.set_margin_end(4);
    toolbar.set_margin_top(4);
    let output = gtk::DropDown::from_strings(&Out::ALL.map(Out::label));
    output.set_tooltip_text(Some("Output"));
    output.set_valign(gtk::Align::Center);
    let start = Out::from_env().unwrap_or(Out::PipeWire);
    output.set_selected(Out::ALL.iter().position(|o| *o == start).unwrap_or(0) as u32);
    toolbar.append(&output);
    // ReplayGain on playback: only the System output can apply it (HDMI is bit-perfect, the
    // amp gets the file as it is).
    let gain = gtk::DropDown::from_strings(&Gain::ALL.map(Gain::label));
    gain.set_tooltip_text(Some("ReplayGain on playback (System output only). Peaks are kept from clipping."));
    gain.set_valign(gtk::Align::Center);
    toolbar.append(&gain);
    // The amp's own volume and mute, over the network: only for the DLNA output.
    let mute = gtk::ToggleButton::new();
    mute.set_icon_name("audio-volume-high-symbolic");
    mute.set_has_frame(false);
    mute.set_tooltip_text(Some("Mute the amp"));
    mute.set_valign(gtk::Align::Center);
    toolbar.append(&mute);
    let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
    volume.set_draw_value(false);
    volume.set_width_request(220);
    volume.set_tooltip_text(Some("Amp volume"));
    volume.set_valign(gtk::Align::Center);
    volume.set_margin_end(6);
    toolbar.append(&volume);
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
    let shuffle = gtk::ToggleButton::new();
    shuffle.set_icon_name("media-playlist-shuffle-symbolic");
    shuffle.set_has_frame(false);
    shuffle.set_tooltip_text(Some("Play in random order"));
    toolbar.append(&shuffle);


    let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 1.0);
    seek.set_hexpand(true);
    seek.set_draw_value(false);
    seek.set_margin_start(6);
    toolbar.append(&seek);

    // Breathing room inside playlist cells and their headers.
    let css = gtk::CssProvider::new();
    css.load_from_string(
        "/* Padding inside the cell's label, not the cell, so a right-click anywhere on a row
            reaches the track menu (cell padding left gaps that fell through). */
         columnview listview row cell { padding: 0; }
         columnview listview row cell > label { padding: 3px 10px; }
         columnview header button { padding-left: 10px; padding-right: 10px; }
         /* Playlist tabs drawn as folder tabs: rounded top corners, a little apart. */
         notebook.folders > header { padding-top: 4px; }
         notebook.folders > header > tabs > tab {
             padding: 6px 16px;
             margin: 0 2px;
             border: 1px solid alpha(currentColor, 0.18);
             border-bottom: none;
             border-radius: 8px 8px 0 0;
             background: alpha(currentColor, 0.04);
         }
         notebook.folders > header > tabs > tab:hover { background: alpha(currentColor, 0.09); }
         notebook.folders > header > tabs > tab:checked {
             background: alpha(currentColor, 0.14);
             border-color: alpha(currentColor, 0.30);
         }",
    );
    gtk::style_context_add_provider_for_display(&gtk::prelude::WidgetExt::display(&win), &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

    let notebook = gtk::Notebook::new();
    notebook.set_scrollable(true);
    notebook.add_css_class("folders");
    let mode_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    mode_box.set_margin_start(6);
    mode_box.set_margin_end(8);
    mode_box.append(&gtk::Label::new(Some("Playlist mode")));
    let mode = gtk::DropDown::from_strings(&["Read only", "Read / write"]);
    mode.set_valign(gtk::Align::Center);
    mode.set_tooltip_text(Some("Read only hides every command that changes existing files (tags, ReplayGain, moving, renaming, deleting). Converting and copying still work."));
    mode_box.append(&mode);
    notebook.set_action_widget(&mode_box, gtk::PackType::Start);
    // Right-clicks nothing else took (the empty part of the tab bar, say) get the playlist
    // menu too; rows, tabs and list space claim theirs first.
    let panel_click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
    notebook.add_controller(panel_click.clone());
    // Breathing room between the playback bar and the tabs.
    notebook.set_margin_top(8);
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
        volume: volume.clone(),
        mute: mute.clone(),
        volume_sync: Cell::new(false),
        amp_volume: Cell::new(None),
        volume_touched: Cell::new(None),
        shuffle: shuffle.clone(),
        calls: remote::start(),
        rev: Cell::new(1),
        error: RefCell::new(String::new()),
        unscrolled: RefCell::new(Default::default()),
        read_only: Cell::new(false),
    });

    {
        let weak = Rc::downgrade(&ui);
        panel_click.connect_pressed(move |g, _, x, y| {
            let (Some(ui), Some(w)) = (weak.upgrade(), g.widget()) else { return };
            let Some(i) = ui.current_tab() else { return };
            let id = ui.tabs.borrow()[i].id;
            g.set_state(gtk::EventSequenceState::Claimed);
            ui.playlist_menu(id, &w, x, y);
        });
    }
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
    action("search", &["<Ctrl>f"], Box::new(|ui| search::open(ui)));
    {
        use crate::sort::Key;
        for (name, how) in [
            ("sort-artist", Sorting::By(Key::Artist, false)),
            ("sort-artist-year", Sorting::By(Key::ArtistYearAlbumDiscTrack, false)),
            ("sort-album", Sorting::By(Key::Album, false)),
            ("sort-track", Sorting::By(Key::TrackNumber, false)),
            ("sort-title", Sorting::By(Key::Title, false)),
            ("sort-path", Sorting::By(Key::Path, false)),
            ("sort-random", Sorting::Randomize),
            ("sort-reverse", Sorting::Reverse),
        ] {
            action(name, &[], Box::new(move |ui| {
                if let Some(i) = ui.current_tab() {
                    let id = ui.tabs.borrow()[i].id;
                    ui.sort_playlist(id, how, true);
                }
            }));
        }
    }
    action("add-folder", &["<Ctrl><Shift>o"], Box::new(|ui| ui.pick(true)));
    action("new-playlist", &["<Ctrl>n"], Box::new(|ui| ui.new_playlist()));
    action("rename-playlist", &["F2"], Box::new(|ui| ui.rename_playlist()));
    action("remove-playlist", &["<Ctrl>w"], Box::new(|ui| ui.remove_playlist()));
    action("quit", &["<Ctrl>q"], Box::new(|ui| ui.win.close()));
    action("remove-selected", &["Delete"], Box::new(|ui| ui.remove_selected(false)));
    action("clear", &[], Box::new(|ui| ui.remove_selected(true)));
    action("convert", &[], Box::new(|ui| dialogs::convert(ui)));
    action("properties", &["<Alt>Return"], Box::new(|ui| dialogs::properties(ui)));
    action("file-ops", &[], Box::new(|ui| dialogs::file_ops(ui, None)));
    action("fo-move", &[], Box::new(|ui| dialogs::file_ops(ui, Some(crate::fileops::Op::Move))));
    action("fo-copy", &[], Box::new(|ui| dialogs::file_ops(ui, Some(crate::fileops::Op::Copy))));
    action("fo-rename", &[], Box::new(|ui| dialogs::file_ops(ui, Some(crate::fileops::Op::Rename))));
    action("fo-link", &[], Box::new(|ui| dialogs::file_ops(ui, Some(crate::fileops::Op::Link))));
    action("delete-files", &[], Box::new(|ui| actions::delete(ui)));
    action("send-to-playlist", &[], Box::new(|ui| actions::send_to_playlist(ui)));
    action("open-folder", &[], Box::new(|ui| actions::open_folder(ui)));
    action("rg-tracks", &[], Box::new(|ui| actions::replaygain(ui, crate::rg::Mode::Tracks)));
    action("rg-album", &[], Box::new(|ui| actions::replaygain(ui, crate::rg::Mode::SingleAlbum)));
    action("rg-tags", &[], Box::new(|ui| actions::replaygain(ui, crate::rg::Mode::ByTags)));
    action("rg-folders", &[], Box::new(|ui| actions::replaygain(ui, crate::rg::Mode::ByFolders)));
    action("rg-remove", &[], Box::new(|ui| actions::remove_replaygain(ui)));
    action("auto-track", &[], Box::new(|ui| actions::auto_track_number(ui)));
    action("format-fields", &[], Box::new(|ui| actions::format_from_fields(ui)));
    action("fill-values", &[], Box::new(|ui| actions::fill_values(ui)));
    action("optimize", &[], Box::new(|ui| actions::optimize(ui, false)));
    action("minimize", &[], Box::new(|ui| actions::optimize(ui, true)));
    action("rewrite-tags", &[], Box::new(|ui| actions::rewrite_tags(ui)));
    action("remove-tags", &[], Box::new(|ui| actions::remove_tags(ui)));
    action("reload-info", &[], Box::new(|ui| actions::reload_info(ui)));
    action("sanitize", &[], Box::new(|ui| actions::sanitize(ui)));
    action("copy-names", &["<Ctrl>c"], Box::new(|ui| actions::copy_names(ui)));
    action("optimize-mp4", &[], Box::new(|ui| actions::format_tidy(ui, &["m4a", "mp4"], "Optimizing MP4 layout")));
    action("rebuild-mp3", &[], Box::new(|ui| actions::format_tidy(ui, &["mp3"], "Rebuilding MP3 streams")));
    action("remove-pictures", &[], Box::new(|ui| actions::remove_pictures(ui)));
    action("play", &[], Box::new(|ui| ui.play()));
    action("pause", &[], Box::new(|ui| ui.player.send(Cmd::TogglePause)));
    action("stop", &[], Box::new(|ui| ui.player.send(Cmd::Stop)));
    action("prev", &[], Box::new(|ui| ui.player.send(Cmd::Prev)));
    action("next", &[], Box::new(|ui| ui.player.send(Cmd::Next)));
    let u = ui.clone();
    let g = gain.clone();
    output.connect_selected_notify(move |d| {
        let o = Out::ALL[(d.selected() as usize).min(2)];
        g.set_sensitive(o == Out::PipeWire);
        u.volume.set_sensitive(o == Out::Dlna);
        u.mute.set_sensitive(o == Out::Dlna);
        u.player.send(Cmd::Output(o));
        u.db.borrow().set_setting("ui.output", o.key());
    });
    let u = ui.clone();
    shuffle.connect_toggled(move |b| {
        u.player.send(Cmd::Shuffle(b.is_active()));
        u.db.borrow().set_setting("ui.shuffle", if b.is_active() { "1" } else { "0" });
    });

    // Last session's choices. BARFOO_OUTPUT, when set, still decides the output.
    let saved = |k: &str| ui.db.borrow().setting(k);
    if std::env::var("BARFOO_OUTPUT").is_err() {
        // Saved by name; the older saves were 0 (HDMI) and 1 (DLNA).
        let o = saved("ui.output").and_then(|v| Out::from_key(&v).or(match v.as_str() { "1" => Some(Out::Dlna), "0" => Some(Out::Hdmi), _ => None }));
        if let Some(o) = o {
            output.set_selected(Out::ALL.iter().position(|x| *x == o).unwrap_or(0) as u32);
        }
    }
    shuffle.set_active(saved("ui.shuffle").as_deref() == Some("1"));
    {
        ui.read_only.set(saved("ui.mode").as_deref() == Some("ro"));
        mode.set_selected(if ui.read_only.get() { 0 } else { 1 });
        let u = ui.clone();
        mode.connect_selected_notify(move |d| {
            u.read_only.set(d.selected() == 0);
            u.db.borrow().set_setting("ui.mode", if d.selected() == 0 { "ro" } else { "rw" });
            u.apply_mode();
        });
    }
    if let (Some(w), Some(h)) = (saved("ui.width").and_then(|v| v.parse::<i32>().ok()), saved("ui.height").and_then(|v| v.parse::<i32>().ok())) {
        win.set_default_size(w.max(400), h.max(300));
    }
    if saved("ui.maximized").as_deref() == Some("1") {
        win.maximize();
    }
    {
        let u = ui.clone();
        gain.connect_selected_notify(move |d| {
            let g = Gain::ALL[(d.selected() as usize).min(3)];
            u.player.send(Cmd::ReplayGain(g));
            u.db.borrow().set_setting("ui.replaygain", g.key());
        });
        let g = saved("ui.replaygain").and_then(|v| Gain::from_key(&v)).unwrap_or(Gain::Off);
        gain.set_selected(Gain::ALL.iter().position(|x| *x == g).unwrap_or(0) as u32);
        ui.player.send(Cmd::ReplayGain(g));
        gain.set_sensitive(Out::ALL[(output.selected() as usize).min(2)] == Out::PipeWire);
        let dlna = Out::ALL[(output.selected() as usize).min(2)] == Out::Dlna;
        ui.volume.set_sensitive(dlna);
        ui.mute.set_sensitive(dlna);
        // Slider moves are gathered for 150 ms, so a drag sends a few changes, not dozens.
        let pending: Rc<Cell<Option<u32>>> = Rc::default();
        let u = ui.clone();
        ui.volume.connect_value_changed(move |s| {
            if u.volume_sync.get() {
                return;
            }
            u.volume_touched.set(Some(std::time::Instant::now()));
            let first = pending.replace(Some(s.value().round() as u32)).is_none();
            if first {
                let (u, pending) = (u.clone(), pending.clone());
                glib::timeout_add_local_once(Duration::from_millis(150), move || {
                    if let Some(v) = pending.take() {
                        u.player.send(Cmd::Volume(v));
                    }
                });
            }
        });
        let u = ui.clone();
        ui.mute.connect_toggled(move |b| {
            // The icon changes at once; the amp's answer follows and confirms it.
            b.set_icon_name(if b.is_active() { "audio-volume-muted-symbolic" } else { "audio-volume-high-symbolic" });
            if !u.volume_sync.get() {
                u.volume_touched.set(Some(std::time::Instant::now()));
                u.player.send(Cmd::Mute(b.is_active()));
            }
        });
    }
    if let Some(page) = saved("ui.page").and_then(|v| v.parse::<i64>().ok()) {
        let i = ui.tabs.borrow().iter().position(|t| t.id == page);
        if let Some(i) = i {
            let page = ui.tabs.borrow()[i].page.clone();
            ui.notebook.set_current_page(ui.notebook.page_num(&page));
        }
    }
    ui.restore_scroll();
    {
        let u = ui.clone();
        win.connect_close_request(move |w| {
            // Silence first, then tidy up.
            u.player.quit();
            u.save_view();
            // Size and maximised state for next time (Wayland doesn't let a program place its
            // own window, so position is left to the desktop).
            let db = u.db.borrow();
            db.set_setting("ui.maximized", if w.is_maximized() { "1" } else { "0" });
            if !w.is_maximized() && w.width() > 0 && w.height() > 0 {
                db.set_setting("ui.width", &w.width().to_string());
                db.set_setting("ui.height", &w.height().to_string());
            }
            glib::Propagation::Proceed
        });
        // Also every few seconds, so a run stopped from the terminal keeps its place.
        let u = ui.clone();
        glib::timeout_add_seconds_local(5, move || {
            u.save_view();
            glib::ControlFlow::Continue
        });
    }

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

    ui.apply_mode();
    win.present();
    ui.resume();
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
    // Launching barfoo again activates the running copy: bring its window forward rather than
    // building a second one (which also tried to open the remote-control port twice).
    app.connect_activate(|app| match app.windows().first() {
        Some(w) => w.present(),
        None => build(app),
    });
    app.run_with_args::<&str>(&[]);
}
