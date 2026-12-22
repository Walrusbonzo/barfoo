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
mod artview;
mod changes;
mod search;
mod dialogs;
mod isoload;
mod settings;
mod lookup;
mod profiler;
mod problems;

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
        "File Path" => Key::Path,
        _ => Key::Column(crate::columns::ALL.iter().find(|c| c.title == title)?.id),
    })
}

struct Tab {
    id: i64,
    store: gio::ListStore,
    sel: gtk::MultiSelection,
    page: gtk::Widget,
    view: gtk::ColumnView,
    columns: Vec<(&'static str, gtk::ColumnViewColumn)>,
}

struct Ui {
    win: gtk::ApplicationWindow,
    notebook: gtk::Notebook,
    status: gtk::Label,
    progress: gtk::Label,
    /// Files are being read for a window about to open (`actions::read_first`).
    reading: Cell<bool>,
    /// Decode problems: a warning in the status bar while there are new ones.
    problems: problems::Indicator,
    /// What the playlist refresh says in the progress label (adds report beside it).
    refresh_text: RefCell<String>,
    /// Folders being added, for the progress label.
    scans: RefCell<Vec<Arc<crate::scan::Progress>>>,
    seek: gtk::Scale,
    tabs: RefCell<Vec<Tab>>,
    db: RefCell<Db>,
    player: Player,
    scan_tx: Sender<(i64, Vec<Track>)>,
    scan_rx: Receiver<(i64, Vec<Track>)>,
    /// Playlist id and row of the track being played. The row is another track's once the
    /// playing one has been taken out of the playlist: `playing_track` says which it is.
    playing: Cell<Option<(i64, u32)>>,
    playing_track: Rc<Cell<i64>>,
    /// The track being played, as it was when it started.
    now: RefCell<Option<Arc<Track>>>,
    /// The playlist the engine's queue was loaded from. It stays when playback stops, so a
    /// track the engine starts by itself (switching to the phone carries on there) is found.
    queue_list: Cell<Option<i64>>,
    info: RefCell<String>,
    duration: Cell<f64>,
    paused: Cell<bool>,
    output: gtk::DropDown,
    /// What each row of `output` is.
    outputs: RefCell<Vec<Choice>>,
    /// Set while `output` is refilled, when its selection changes by itself.
    refilling: Cell<bool>,
    gain: gtk::DropDown,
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
    /// What the phone output's app should play (for the remote API's state).
    phone: RefCell<Option<crate::engine::PhoneStream>>,
    /// Playlists whose remembered scroll position hasn't been put back yet (a tab gets its
    /// size only once shown); they are left out when positions are saved.
    unscrolled: RefCell<std::collections::HashSet<i64>>,
    art: artview::Art,
    /// Set while columns are moved to match a new order (their own change signals are ignored).
    reordering: Cell<bool>,
    /// Ids of the columns shown (columns::ALL order).
    visible_columns: RefCell<Vec<String>>,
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

/// A row of the output drop-down.
#[derive(Clone, PartialEq)]
struct Choice {
    out: Out,
    /// Which renderer, for DLNA (None: the one the settings name).
    device: Option<crate::dlna::Device>,
}

impl Choice {
    /// The outputs there are: a DLNA one for each renderer found by searching in Settings.
    fn all() -> Vec<Choice> {
        let on = |out| Choice { out, device: None };
        let devices = crate::config::settings().dlna_devices;
        let named = crate::config::dlna_renderer().to_lowercase();
        // One asked for by name without a search (in the settings file or the environment).
        let unlisted = !named.is_empty() && !devices.iter().any(|d| d.name.to_lowercase().contains(&named));
        let mut all = vec![on(Out::PipeWire), on(Out::Hdmi)];
        all.extend(devices.into_iter().map(|d| Choice { out: Out::Dlna, device: Some(d) }));
        if unlisted || Out::from_env() == Some(Out::Dlna) {
            all.push(on(Out::Dlna));
        }
        all.push(on(Out::Phone));
        all
    }

    /// Which device, as the companion app names it ("": known only by name).
    fn id(&self) -> String {
        self.device.as_ref().map(|d| d.id.clone()).unwrap_or_default()
    }

    fn label(&self) -> String {
        match (&self.device, self.out) {
            (Some(d), _) => d.label(),
            (None, Out::Dlna) => match crate::config::dlna_renderer() {
                n if n.is_empty() => Out::Dlna.label().to_string(),
                n => format!("DLNA: {n}"),
            },
            (None, o) => o.label().to_string(),
        }
    }
}

fn output_model(all: &[Choice]) -> gtk::StringList {
    let labels: Vec<String> = all.iter().map(Choice::label).collect();
    gtk::StringList::new(&labels.iter().map(String::as_str).collect::<Vec<_>>())
}

impl Ui {
    /// The output chosen in the drop-down.
    fn choice(&self) -> Choice {
        self.outputs.borrow().get(self.output.selected() as usize).cloned().unwrap_or(Choice { out: Out::PipeWire, device: None })
    }

    /// Choose the row for which `is` holds, if there is one.
    fn choose_output(&self, is: impl Fn(&Choice) -> bool) -> bool {
        let at = self.outputs.borrow().iter().position(is);
        // Borrowed no longer: selecting runs `output_changed`.
        at.inspect(|i| self.output.set_selected(*i as u32)).is_some()
    }

    /// Switch to the DLNA output: the renderer last used, or else the first there is.
    fn choose_dlna(&self) -> bool {
        if self.choice().out == Out::Dlna {
            return true;
        }
        // By its id, as two can have the same name; by name when one is asked for that way.
        let last = self.db.borrow().setting("ui.output.device").filter(|_| crate::config::overridden("BARFOO_RENDERER").is_none());
        if last.is_some_and(|id| self.choose_output(|c| c.device.as_ref().is_some_and(|d| d.id == id))) {
            return true;
        }
        let named = crate::config::dlna_renderer().to_lowercase();
        (!named.is_empty() && self.choose_output(|c| c.device.as_ref().is_some_and(|d| d.name.to_lowercase().contains(&named)))) || self.choose_output(|c| c.out == Out::Dlna)
    }

    /// The renderers found have changed: list them, keeping the output in use.
    fn refresh_outputs(&self) {
        let before = self.choice();
        let all = Choice::all();
        let same = |c: &Choice| c.out == before.out && c.device.as_ref().map(|d| &d.id) == before.device.as_ref().map(|d| &d.id);
        // The output named in the settings may since have been found, and have its own row.
        let named = crate::config::dlna_renderer();
        let found = |c: &Choice| before.out == Out::Dlna && before.device.is_none() && c.device.as_ref().is_some_and(|d| d.name == named);
        let at = all.iter().position(same).or_else(|| all.iter().position(found));
        self.refilling.set(true);
        self.output.set_model(Some(&output_model(&all)));
        self.outputs.replace(all);
        self.output.set_selected(at.unwrap_or(0) as u32);
        self.refilling.set(false);
        if at.is_none() {
            self.output_changed();
        }
    }

    fn output_changed(&self) {
        if self.refilling.get() {
            return;
        }
        let c = self.choice();
        self.gain.set_sensitive(c.out == Out::PipeWire);
        self.volume.set_sensitive(c.out == Out::Dlna);
        self.mute.set_sensitive(c.out == Out::Dlna);
        if let Some(d) = &c.device {
            self.player.send(Cmd::Renderer(d.clone()));
            self.db.borrow().set_setting("ui.output.device", &d.id);
            // Also for runs without a window, and for the companion app's "DLNA amp".
            let s = crate::config::settings();
            if s.dlna_renderer != d.name {
                let _ = crate::config::save(&crate::config::Settings { dlna_renderer: d.name.clone(), ..s });
            }
        }
        self.player.send(Cmd::Output(c.out));
        // The phone output lasts only while the app is there to play: not kept for next time.
        if c.out != Out::Phone {
            self.db.borrow().set_setting("ui.output", c.out.key());
        }
    }

    fn add_tab(self: &Rc<Self>, id: i64, name: &str, tracks: Vec<Track>) {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let items: Vec<glib::BoxedAnyObject> =
            tracks.into_iter().map(|t| glib::BoxedAnyObject::new(Arc::new(t))).collect();
        store.extend_from_slice(&items);
        let sel = gtk::MultiSelection::new(Some(store.clone()));
        let view = gtk::ColumnView::new(Some(sel.clone()));
        view.set_show_row_separators(false);
        // Columns are moved by barfoo's own heading drag (below), not GTK's.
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
        // Every column is made; the chosen ones are shown (right-click the headings to choose).
        let mut cols = Vec::new();
        for c in self.column_order() {
            let id = c.id;
            let column = if id == "album_art" {
                self.art_column(&store)
            } else {
                column(c.title, c.width, c.width == 0, c.right, m, move |t| crate::columns::text(id, t))
            };
            column.set_visible(self.visible_columns.borrow().iter().any(|v| v == id));
            view.append_column(&column);
            cols.push((id, column));
        }
        // Drag a heading sideways to move its column (barfoo does this itself; clicks still sort
        // and the edges still resize).
        {
            let drag = gtk::GestureDrag::new();
            drag.set_propagation_phase(gtk::PropagationPhase::Capture);
            let start: Rc<Cell<Option<(usize, f64)>>> = Rc::default();
            let (v, st) = (view.clone(), start.clone());
            drag.connect_drag_begin(move |g, x, y| {
                st.set(None);
                let Some((titles, header_h)) = header_titles(&v) else { return };
                if y > header_h {
                    return;
                }
                for (i, (left, width)) in titles.iter().enumerate() {
                    if x >= *left && x < left + width {
                        // Near either edge is a resize handle: leave that to GTK. Anywhere
                        // else the press is barfoo's from the start (GTK's heading would take
                        // it and sort on release): a click sorts, a drag moves the column.
                        if left + width - x > 8.0 && x - left > 6.0 {
                            st.set(Some((i, x)));
                            g.set_state(gtk::EventSequenceState::Claimed);
                        }
                        break;
                    }
                }
            });
            let st = start.clone();
            let v = view.clone();
            drag.connect_drag_update(move |g, dx, _| {
                let Some((from, x0)) = st.get() else { return };
                if dx.abs() <= 12.0 {
                    return;
                }
                if let Some(w) = g.widget() {
                    w.set_cursor_from_name(Some("grabbing"));
                }
                // Show where the column will land: a line on the edge of the heading it will
                // sit beside, and the dragged heading dimmed.
                let Some(titles) = header_title_widgets(&v) else { return };
                let x = x0 + dx;
                let to = titles.iter().position(|(_, l, w)| x < l + w).unwrap_or(titles.len().saturating_sub(1));
                for (i, (t, _, _)) in titles.iter().enumerate() {
                    t.remove_css_class("drop-left");
                    t.remove_css_class("drop-right");
                    if i == from {
                        t.add_css_class("dragging");
                    }
                    if i == to && to != from {
                        t.add_css_class(if to > from { "drop-right" } else { "drop-left" });
                    }
                }
            });
            let (v, st, weak) = (view.clone(), start.clone(), Rc::downgrade(self));
            drag.connect_drag_end(move |g, dx, _| {
                if let Some(w) = g.widget() {
                    w.set_cursor_from_name(None);
                }
                for (t, _, _) in header_title_widgets(&v).unwrap_or_default() {
                    for c in ["drop-left", "drop-right", "dragging"] {
                        t.remove_css_class(c);
                    }
                }
                let Some((from, x0)) = st.take() else { return };
                let all: Vec<gtk::ColumnViewColumn> =
                    (0..v.columns().n_items()).filter_map(|i| v.columns().item(i).and_downcast::<gtk::ColumnViewColumn>()).collect();
                let shown: Vec<gtk::ColumnViewColumn> = all.iter().filter(|c| c.is_visible()).cloned().collect();
                if dx.abs() <= 12.0 {
                    // A click: sort by this column, the other way round if it already is.
                    let Some(col) = shown.get(from) else { return };
                    let sorter = v.sorter().and_downcast::<gtk::ColumnViewSorter>();
                    let again = sorter.as_ref().is_some_and(|s| s.primary_sort_column().as_ref() == Some(col) && s.primary_sort_order() == gtk::SortType::Ascending);
                    v.sort_by_column(Some(col), if again { gtk::SortType::Descending } else { gtk::SortType::Ascending });
                    return;
                }
                let Some((titles, _)) = header_titles(&v) else { return };
                let x = x0 + dx;
                let to = titles
                    .iter()
                    .position(|(left, width)| x < left + width)
                    .unwrap_or(titles.len().saturating_sub(1));
                if to == from {
                    return;
                }
                // Move the dragged column to the target's place.
                let (Some(col), Some(target)) = (shown.get(from).cloned(), shown.get(to)) else { return };
                let Some(target_pos) = all.iter().position(|c| c == target) else { return };
                if weak.upgrade().is_some() {
                    v.insert_column(target_pos as u32, &col);
                }
            });
            view.add_controller(drag);
            // Right-click on the headings: the column chooser (caught before GTK's headings
            // can swallow it).
            let pick = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
            pick.set_propagation_phase(gtk::PropagationPhase::Capture);
            let (v, weak) = (view.clone(), Rc::downgrade(self));
            pick.connect_pressed(move |g, _, x, y| {
                let Some(ui) = weak.upgrade() else { return };
                let Some((_, header_h)) = header_titles(&v) else { return };
                if y <= header_h {
                    g.set_state(gtk::EventSequenceState::Claimed);
                    ui.columns_menu(v.upcast_ref(), x, y);
                }
            });
            view.add_controller(pick);
        }
        // A heading dragged to a new place: remember the order and use it in every playlist.
        {
            let weak = Rc::downgrade(self);
            let mine = cols.clone();
            view.columns().connect_items_changed(move |model, _, _, _| {
                let Some(ui) = weak.upgrade() else { return };
                if ui.reordering.get() {
                    return;
                }
                let order: Vec<&'static str> = (0..model.n_items())
                    .filter_map(|i| model.item(i).and_downcast::<gtk::ColumnViewColumn>())
                    .filter_map(|c| mine.iter().find(|(_, m)| *m == c).map(|(id, _)| *id))
                    .collect();
                if order.len() == mine.len() {
                    ui.set_column_order(&order);
                }
            });
        }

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
        // The scroll bar gets its own strip instead of floating over the last column.
        scroll.set_overlay_scrolling(false);
        // Files and folders dropped from the file manager are added to this playlist.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        drop.connect_drop(move |_, value, _, _| {
            let (Some(ui), Ok(list)) = (weak.upgrade(), value.get::<gdk::FileList>()) else { return false };
            let paths: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
            if paths.is_empty() {
                return false;
            }
            ui.scans.borrow_mut().push(crate::scan::spawn(paths, id, ui.scan_tx.clone()));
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
                // On the column headings: choose the columns. Elsewhere: the playlist menu.
                let mut at = w.pick(x, y, gtk::PickFlags::DEFAULT);
                while let Some(p) = at {
                    if p.css_name() == "header" && p.parent().is_some_and(|q| q.css_name() == "columnview") {
                        return ui.columns_menu(&w, x, y);
                    }
                    at = p.parent();
                }
                ui.playlist_menu(id, &w, x, y);
            });
            w.add_controller(click);
        }
        self.notebook.append_page(&scroll, Some(&label));
        self.tabs.borrow_mut().push(Tab { id, store, sel, page: scroll.upcast(), view: view.clone(), columns: cols });
    }

    fn scroller(tab: &Tab) -> Option<gtk::Adjustment> {
        tab.page.downcast_ref::<gtk::ScrolledWindow>().map(|s| s.vadjustment())
    }

    /// Entries saved without bitrate, size, ReplayGain and the other column data (bitrate 0)
    /// are read again from their files in the background, and their rows and saved entries
    /// filled in, in batches. The status bar counts down.
    fn fill_details(self: &Rc<Self>) {
        let mut seen = std::collections::HashSet::new();
        let mut paths: Vec<String> = Vec::new();
        for tab in self.tabs.borrow().iter() {
            for i in 0..tab.store.n_items() {
                if let Some(o) = tab.store.item(i) {
                    let t = track_of(&o);
                    if t.bitrate == 0 && seen.insert(t.path.clone()) {
                        paths.push(t.path.clone());
                    }
                }
            }
        }
        self.refresh_paths(paths, "Updating track details");
    }

    /// Playlist menu > Refresh playlist: read every file in the playlist again.
    fn refresh_playlist(self: &Rc<Self>) {
        let Some(i) = self.current_tab() else { return };
        let mut seen = std::collections::HashSet::new();
        let paths: Vec<String> = {
            let tabs = self.tabs.borrow();
            let store = &tabs[i].store;
            (0..store.n_items()).filter_map(|r| store.item(r)).map(|o| track_of(&o).path.clone()).filter(|p| seen.insert(p.clone())).collect()
        };
        self.refresh_paths(paths, "Refreshing playlist");
    }

    /// Read these files again in the background, the number of parallel reads tuned as it
    /// goes, and fill in their rows and saved entries in batches; progress in the status bar.
    fn refresh_paths(self: &Rc<Self>, paths: Vec<String>, what: &'static str) {
        if paths.is_empty() {
            return;
        }
        let total = paths.len();
        let queue = Arc::new(std::sync::Mutex::new(paths));
        let (tx, rx) = channel::<(String, Vec<Track>)>();
        // Up to MAX readers; only the first `active` work. The number is tuned as it goes:
        // more while that makes it faster, fewer when it stops helping.
        const MAX: usize = 24;
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(2));
        for n in 0..MAX {
            let (queue, tx, active) = (queue.clone(), tx.clone(), active.clone());
            std::thread::spawn(move || loop {
                if n >= active.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(200));
                    if queue.lock().unwrap().is_empty() {
                        return;
                    }
                    continue;
                }
                let Some(p) = queue.lock().unwrap().pop() else { return };
                // A fault in barfoo's own reading of one file mustn't end this reader: the
                // others may be waiting their turn behind it.
                let fresh = match std::panic::catch_unwind(|| crate::decode::probe_every(&p)) {
                    Ok(r) => r.unwrap_or_default(),
                    Err(e) => {
                        crate::errlog::report(&p, &format!("not read again: barfoo failed reading it ({})", crate::errlog::panic_text(&*e)));
                        Vec::new()
                    }
                };
                if tx.send((p, fresh)).is_err() {
                    return;
                }
            });
        }
        drop(tx);
        let weak = Rc::downgrade(self);
        let mut done = 0usize;
        // Tuning: files per second over each 4-second window, compared with the last one.
        let mut window = (std::time::Instant::now(), 0usize);
        let mut last_rate = 0.0f64;
        let mut step: i32 = 1;
        let mut rate_shown = 0.0f64;
        glib::timeout_add_local(Duration::from_millis(700), move || {
            let Some(ui) = weak.upgrade() else { return glib::ControlFlow::Break };
            let mut batch: std::collections::HashMap<String, Vec<Track>> = std::collections::HashMap::new();
            let mut finished = false;
            loop {
                match rx.try_recv() {
                    Ok((p, fresh)) => {
                        done += 1;
                        window.1 += 1;
                        batch.insert(p, fresh);
                        if batch.len() >= 5000 {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(_) => {
                        finished = true;
                        break;
                    }
                }
            }
            ui.apply_reprobe_batch(&batch);
            if finished {
                ui.refresh_text.borrow_mut().clear();
                ui.show_progress();
                // Rows on screen were updated in place: have them drawn again.
                for tab in ui.tabs.borrow().iter() {
                    let n = tab.store.n_items();
                    tab.store.items_changed(0, n, n);
                }
                return glib::ControlFlow::Break;
            }
            let secs = window.0.elapsed().as_secs_f64();
            if secs >= 4.0 {
                let rate = window.1 as f64 / secs;
                let n = active.load(std::sync::atomic::Ordering::Relaxed) as i32;
                // Hill-climb: keep going the same way while it helps, turn round when it doesn't.
                if last_rate > 0.0 && rate < last_rate * 0.97 {
                    step = -step;
                }
                let next = (n + step).clamp(1, MAX as i32);
                active.store(next as usize, std::sync::atomic::Ordering::Relaxed);
                last_rate = rate;
                rate_shown = rate;
                window = (std::time::Instant::now(), 0);
            }
            let n = active.load(std::sync::atomic::Ordering::Relaxed);
            let speed = if rate_shown > 0.0 { format!(" · {rate_shown:.0} files/s") } else { String::new() };
            *ui.refresh_text.borrow_mut() = format!(
                "{what}: {} of {total} left · {n} file{} at a time{speed}",
                total - done,
                if n == 1 { "" } else { "s" }
            );
            ui.show_progress();
            glib::ControlFlow::Continue
        });
    }

    /// Many files' fresh information at once: one pass over the playlists, one transaction.
    /// Rows are updated in place, so selection and scroll position stay as they are while
    /// this runs; rows on screen show the new details when next drawn.
    fn apply_reprobe_batch(&self, batch: &std::collections::HashMap<String, Vec<Track>>) {
        if batch.is_empty() {
            return;
        }
        let fresh = |t: &Track| -> Track {
            let found = batch.get(&t.path).map(Vec::as_slice).unwrap_or_default();
            // A bitrate of at least 1 marks the entry as done, so it isn't read again next start.
            match found.iter().find(|n| n.subtrack == t.subtrack) {
                Some(new) => Track {
                    title: new.title.clone(),
                    artist: new.artist.clone(),
                    album: new.album.clone(),
                    track_no: new.track_no.clone(),
                    year: new.year.clone(),
                    disc: new.disc.clone(),
                    album_artist: new.album_artist.clone(),
                    genre: new.genre.clone(),
                    composer: new.composer.clone(),
                    comment: new.comment.clone(),
                    track_gain: new.track_gain.clone(),
                    track_peak: new.track_peak.clone(),
                    album_gain: new.album_gain.clone(),
                    album_peak: new.album_peak.clone(),
                    bitrate: new.bitrate.max(1),
                    size: new.size,
                    ..t.clone()
                },
                // A cue-sheet track (its audio file read alone is one whole-file track): the
                // file's details, its share of the size, and its own titles kept.
                None => match found.iter().find(|n| n.subtrack == 0) {
                    Some(file) => Track {
                        album_artist: if t.album_artist.is_empty() { file.album_artist.clone() } else { t.album_artist.clone() },
                        genre: file.genre.clone(),
                        composer: file.composer.clone(),
                        comment: file.comment.clone(),
                        album_gain: file.album_gain.clone(),
                        album_peak: file.album_peak.clone(),
                        bitrate: file.bitrate.max(1),
                        size: if file.duration > 0.0 { (file.size as f64 * t.duration / file.duration) as u64 } else { 0 },
                        ..t.clone()
                    },
                    // The file couldn't be read (gone, or not audio): marked done as it is.
                    None => Track { bitrate: t.bitrate.max(1), ..t.clone() },
                },
            }
        };
        // barfoo.xml of files with cue-sheet tracks, read once per file.
        let mut xml: std::collections::HashMap<String, Option<crate::metabase::Metabase>> = std::collections::HashMap::new();
        let mut save: Vec<Track> = Vec::new();
        let mut saved = std::collections::HashSet::new();
        for tab in self.tabs.borrow().iter() {
            for i in 0..tab.store.n_items() {
                let Some(obj) = tab.store.item(i) else { continue };
                let Some(boxed) = obj.downcast_ref::<glib::BoxedAnyObject>() else { continue };
                if !batch.contains_key(&boxed.borrow::<Arc<Track>>().path) {
                    continue;
                }
                let mut t = fresh(&boxed.borrow::<Arc<Track>>());
                if t.subtrack > 0 && crate::metabase::sidecar(&t.path) && !batch[&t.path].iter().any(|n| n.subtrack == t.subtrack) {
                    let mb = xml.entry(t.path.clone()).or_insert_with(|| crate::metabase::load(&t.path));
                    if let Some(mb) = mb {
                        mb.apply(&mut t);
                    }
                }
                if saved.insert((t.path.clone(), t.subtrack)) {
                    save.push(t.clone());
                }
                *boxed.borrow_mut::<Arc<Track>>() = Arc::new(t);
            }
        }
        let _ = self.db.borrow_mut().update_meta_many(&save);
        self.changed();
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
        // What is playing and where, to carry on from at the next start: "" when stopped, or
        // when the track playing was taken out of its playlist.
        let resume = self
            .playing
            .get()
            .and_then(|(playlist, row)| {
                let id = self.tabs.borrow().iter().find(|t| t.id == playlist).and_then(|t| t.store.item(row)).map(|o| track_of(&o).id)?;
                (id == self.playing_track.get()).then(|| format!("{playlist}:{row}:{id}:{:.1}:{}", self.seek.value(), self.paused.get() as u8))
            })
            .unwrap_or_default();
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
        for a in ["rg-remove", "auto-track", "format-fields", "fill-values", "mb-lookup", "properties", "rg-tracks", "rg-tags", "rg-folders"] {
            enable(a, taggable > 0);
        }
        enable("rg-album", taggable > 1);
        for a in ["fo-move", "fo-copy", "fo-rename", "file-ops"] {
            enable(a, plain > 0);
        }
        if self.read_only.get() {
            self.apply_mode();
        }
        // Nested: submenus open beside the menu, as on the desktop, and each is sized to its own
        // items (the default sliding style squeezes the top level into a scrolled box).
        let pop = gtk::PopoverMenu::from_model_full(&menu, gtk::PopoverMenuFlags::NESTED);
        // Anchored to the whole playlist area, so the menu has the window's room to open in.
        let anchor: gtk::Widget = self.notebook.clone().upcast();
        let at = widget.compute_point(&anchor, &gtk::graphene::Point::new(x as f32, y as f32)).unwrap_or(gtk::graphene::Point::new(x as f32, y as f32));
        pop.set_parent(&anchor);
        pop.set_has_arrow(false);
        pop.set_position(gtk::PositionType::Bottom);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(at.x() as i32, at.y() as i32, 1, 1)));
        let (app, read_only) = (self.win.application(), self.read_only.get());
        pop.connect_closed(move |p| {
            // The greying out was for this selection: the keyboard shortcuts work on whatever
            // is selected next, within what the playlist's mode allows.
            for name in BY_SELECTION {
                if let Some(a) = app.as_ref().and_then(|app| app.lookup_action(name)).and_downcast::<gio::SimpleAction>() {
                    a.set_enabled(!(read_only && WRITE_ACTIONS.contains(name)));
                }
            }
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

    /// Fresh information read back from files after they were changed, by path.
    fn apply_reprobe(&self, fresh: &std::collections::HashMap<String, Vec<Track>>) {
        if fresh.is_empty() {
            return;
        }
        // Saved playlists too, each row by its track (disc images have one per track).
        let mut save: Vec<Track> = fresh.values().flatten().cloned().collect();
        // Cue-sheet tracks of a file tagged in barfoo.xml (the file read alone is one
        // whole-file track): their rows with the XML on top, read once per file.
        let cue = RefCell::new((std::collections::HashMap::new(), std::collections::HashMap::new()));
        self.update_tracks(|t| {
            let Some(new) = fresh.get(&t.path)?.iter().find(|n| n.subtrack == t.subtrack) else {
                if t.subtrack == 0 || !crate::metabase::sidecar(&t.path) {
                    return None;
                }
                let (xml, saved) = &mut *cue.borrow_mut();
                let mb = xml.entry(t.path.clone()).or_insert_with(|| crate::metabase::load(&t.path)).as_ref()?;
                let mut n = t.clone();
                mb.apply(&mut n);
                saved.entry((n.path.clone(), n.subtrack)).or_insert_with(|| n.clone());
                return Some(n);
            };
            Some(Track {
                title: new.title.clone(),
                artist: new.artist.clone(),
                album: new.album.clone(),
                track_no: new.track_no.clone(),
                year: new.year.clone(),
                disc: new.disc.clone(),
                album_artist: new.album_artist.clone(),
                genre: new.genre.clone(),
                composer: new.composer.clone(),
                comment: new.comment.clone(),
                track_gain: new.track_gain.clone(),
                track_peak: new.track_peak.clone(),
                album_gain: new.album_gain.clone(),
                album_peak: new.album_peak.clone(),
                bitrate: new.bitrate,
                size: new.size,
                ..t.clone()
            })
        });
        save.extend(cue.into_inner().1.into_values());
        let _ = self.db.borrow_mut().update_meta_many(&save);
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
        lists.append(Some("Refresh playlist"), Some("app.refresh-playlist"));
        lists.append_submenu(Some("Sort"), &sort_menu());
        menu.append_section(None, &lists);
        let add = gio::Menu::new();
        add.append(Some("Add file(s)…"), Some("app.add-files"));
        add.append(Some("Add folder(s)…"), Some("app.add-folder"));
        add.append(Some("Clear playlist"), Some("app.clear"));
        menu.append_section(None, &add);
        let settings = gio::Menu::new();
        settings.append(Some("Settings…"), Some("app.settings"));
        menu.append_section(None, &settings);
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

    /// Right-click on the column headings: tick the columns to show.
    fn columns_menu(self: &Rc<Self>, widget: &gtk::Widget, x: f64, y: f64) {
        // Tick and untick as many as wanted; the playlists change when the chooser closes.
        let pop = gtk::Popover::new();
        let grid = gtk::Grid::builder().column_spacing(18).row_spacing(2).margin_top(8).margin_bottom(8).margin_start(10).margin_end(10).build();
        let pending: Rc<RefCell<Vec<(&'static str, bool)>>> = Rc::default();
        for (col, ids) in COLUMN_GROUPS.iter().enumerate() {
            for (row, id) in ids.iter().enumerate() {
                let Some(c) = crate::columns::by_id(id) else { continue };
                let shown = self.visible_columns.borrow().iter().any(|v| v == id);
                let check = gtk::CheckButton::with_label(c.title);
                check.set_active(shown);
                pending.borrow_mut().push((c.id, shown));
                let (p, cid) = (pending.clone(), c.id);
                check.connect_toggled(move |b| {
                    if let Some(e) = p.borrow_mut().iter_mut().find(|(i, _)| *i == cid) {
                        e.1 = b.is_active();
                    }
                });
                grid.attach(&check, col as i32, row as i32, 1, 1);
            }
        }
        pop.set_child(Some(&grid));
        let anchor: gtk::Widget = self.notebook.clone().upcast();
        let at = widget.compute_point(&anchor, &gtk::graphene::Point::new(x as f32, y as f32)).unwrap_or(gtk::graphene::Point::new(x as f32, y as f32));
        pop.set_parent(&anchor);
        pop.set_has_arrow(false);
        pop.set_position(gtk::PositionType::Bottom);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(at.x() as i32, at.y() as i32, 1, 1)));
        let weak = Rc::downgrade(self);
        pop.connect_closed(move |p| {
            if let Some(ui) = weak.upgrade() {
                let wanted = pending.borrow().clone();
                // Show the new ones first, so hiding can't leave no column at all.
                for (id, on) in wanted.iter().filter(|(_, on)| *on).chain(wanted.iter().filter(|(_, on)| !*on)) {
                    let now = ui.visible_columns.borrow().iter().any(|v| v == id);
                    if now != *on {
                        ui.set_column_visible(id, *on);
                    }
                }
            }
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        pop.popup();
    }

    /// The columns in the order they were last arranged (new ones at the end).
    fn column_order(&self) -> Vec<&'static crate::columns::Column> {
        let saved = self.db.borrow().setting("ui.column_order").unwrap_or_default();
        let mut out: Vec<&'static crate::columns::Column> = saved.split(',').filter_map(crate::columns::by_id).collect();
        for c in crate::columns::ALL {
            if !out.iter().any(|o| o.id == c.id) {
                out.push(c);
            }
        }
        out
    }

    /// Save a new column order and apply it to every playlist.
    fn set_column_order(&self, order: &[&'static str]) {
        self.db.borrow().set_setting("ui.column_order", &order.join(","));
        self.reordering.set(true);
        for tab in self.tabs.borrow().iter() {
            for (pos, id) in order.iter().enumerate() {
                if let Some((_, col)) = tab.columns.iter().find(|(c, _)| c == id) {
                    let now = (0..tab.view.columns().n_items())
                        .position(|i| tab.view.columns().item(i).and_downcast::<gtk::ColumnViewColumn>().as_ref() == Some(col));
                    if now != Some(pos) {
                        tab.view.insert_column(pos as u32, col);
                    }
                }
            }
        }
        self.reordering.set(false);
    }

    /// Show or hide a column in every playlist, and remember the choice. One column always stays.
    fn set_column_visible(&self, id: &str, on: bool) -> bool {
        let mut visible = self.visible_columns.borrow_mut();
        if !on && visible.len() <= 1 {
            return false;
        }
        visible.retain(|v| v != id);
        if on {
            visible.push(id.to_string());
        }
        // Kept in the columns' own order.
        visible.sort_by_key(|v| crate::columns::ALL.iter().position(|c| c.id == v).unwrap_or(usize::MAX));
        self.db.borrow().set_setting("ui.columns", &visible.join(","));
        for tab in self.tabs.borrow().iter() {
            for (cid, col) in &tab.columns {
                if *cid == id {
                    col.set_visible(on);
                }
            }
        }
        true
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
            let n = tab.store.n_items();
            let mut rows: Vec<glib::Object> = Vec::with_capacity(n as usize);
            let mut changes = 0;
            for i in 0..n {
                let Some(obj) = tab.store.item(i) else { continue };
                match f(&track_of(&obj)) {
                    Some(t) => {
                        rows.push(glib::BoxedAnyObject::new(Arc::new(t)).upcast());
                        changes += 1;
                    }
                    None => rows.push(obj),
                }
            }
            let changed = changes > 0;
            if changes > 50 {
                // Many rows at once: swap them all in one go rather than one by one.
                tab.store.splice(0, n, &rows);
            } else if changed {
                for (i, obj) in rows.iter().enumerate() {
                    if tab.store.item(i as u32).as_ref() != Some(obj) {
                        tab.store.splice(i as u32, 1, std::slice::from_ref(obj));
                    }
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
        // The player is told where the playing track is now (rows removed above it, a sort),
        // or where the track after it is when it was removed, so "next" carries on from there.
        let here = self.playing.get().is_some_and(|(p, _)| p == tab.id);
        let playing = if here { self.playing_track.get() } else { 0 };
        if let Some(i) = self.player.requeue(q, playing) {
            self.playing.set(Some((tab.id, i as u32)));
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
        self.queue_list.set(Some(playlist));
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

    fn add_paths(&self, paths: Vec<PathBuf>) {
        let Some(i) = self.current_tab() else { return };
        let id = self.tabs.borrow()[i].id;
        self.scans.borrow_mut().push(crate::scan::spawn(paths, id, self.scan_tx.clone()));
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
                // The row, when it still holds the track playing, and that track as it is now.
                let row = playing.and_then(|(p, row)| {
                    let tabs = self.tabs.borrow();
                    let t = track_of(&tabs.iter().find(|t| t.id == p)?.store.item(row)?);
                    (t.id == self.playing_track.get()).then_some((row as usize, t))
                });
                let now = self.now.borrow().clone();
                Ok(remote::state_json(&remote::Snapshot {
                    playing: playing.map(|(p, _)| (p, row.as_ref().map(|r| r.0))),
                    track: row.as_ref().map(|r| &*r.1).or(now.as_deref()),
                    position: if playing.is_some() { self.seek.value() } else { 0.0 },
                    paused: self.paused.get(),
                    info: &self.info.borrow(),
                    output: self.choice().out,
                    devices: self.outputs.borrow().iter().filter(|c| c.out == Out::Dlna).map(|c| (c.id(), c.label())).collect(),
                    device: match self.choice() {
                        c if c.out == Out::Dlna => Some(c.id()),
                        _ => crate::config::dlna_device().map(|d| d.id),
                    },
                    volume: self.amp_volume.get(),
                    shuffle: self.shuffle.is_active(),
                    rev: self.rev.get(),
                    error: &self.error.borrow(),
                    phone: self.phone.borrow().as_ref(),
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
                self.scans.borrow_mut().push(crate::scan::spawn(paths, id, self.scan_tx.clone()));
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
            Call::Output(o, phone, device) => {
                if let Some((client, quality)) = phone {
                    self.player.send(Cmd::PhoneTarget { client, quality });
                }
                // Setting the drop-down sends the command (when it changes), as a click would.
                if let Some(id) = device {
                    if !self.choose_output(|c| c.out == Out::Dlna && c.id() == id) {
                        return Err("that DLNA device is no longer in barfoo's list".into());
                    }
                } else if o == Out::Dlna && !self.choose_dlna() {
                    return Err("no DLNA device yet: search for one in barfoo's Settings".into());
                }
                if o != Out::Dlna {
                    self.choose_output(|c| c.out == o);
                }
                ok
            }
            Call::PhoneReport { client, gen, position, state } => {
                self.player.send(Cmd::PhoneReport { client, gen, position, state });
                ok
            }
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
            Call::Search(query, only) => {
                let mut hits = remote::Hits::default();
                for tab in self.tabs.borrow().iter().filter(|t| only.is_none_or(|o| o == t.id)) {
                    for row in 0..tab.store.n_items() {
                        if let Some(o) = tab.store.item(row) {
                            hits.check(&query, tab.id, row as usize, &track_of(&o));
                        }
                    }
                }
                Ok(hits.json())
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

    /// The progress label: a refresh, and folders being added.
    fn show_progress(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let mut scans = self.scans.borrow_mut();
        // An add is over once it has finished and every batch it sent is in the playlist.
        scans.retain(|s| !s.finished.load(Relaxed));
        let mut parts = Vec::new();
        if !scans.is_empty() {
            if scans.iter().all(|s| s.listed.load(Relaxed)) {
                let total: usize = scans.iter().map(|s| s.total.load(Relaxed)).sum();
                let read: usize = scans.iter().map(|s| s.read.load(Relaxed)).sum();
                let n: usize = scans.iter().map(|s| s.active.load(Relaxed)).sum();
                let rate: f64 = scans.iter().map(|s| f64::from_bits(s.rate.load(Relaxed))).sum();
                let speed = if rate > 0.0 { format!(" · {rate:.0} files/s") } else { String::new() };
                parts.push(format!(
                    "Adding: {} of {total} files left · {n} file{} at a time{speed}",
                    total.saturating_sub(read),
                    if n == 1 { "" } else { "s" }
                ));
            } else {
                let found: usize = scans.iter().map(|s| s.found.load(Relaxed)).sum();
                parts.push(format!("Adding: looking for files, {found} found"));
            }
        }
        let refresh = self.refresh_text.borrow();
        if !refresh.is_empty() {
            parts.push(refresh.clone());
        }
        let text = parts.join("   ·   ");
        if self.progress.text() != text.as_str() {
            self.progress.set_text(&text);
        }
    }

    fn tick(self: &Rc<Self>) {
        self.art_poll();
        let new = crate::errlog::take_new();
        if !new.is_empty() {
            self.problems.add(&new);
        }
        while let Ok(req) = self.calls.try_recv() {
            let _ = req.reply.send(self.remote(req.call));
        }
        self.show_progress();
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
                    let playlist = self.queue_list.get().unwrap_or(0);
                    self.playing.set(Some((playlist, idx as u32)));
                    if let Some(t) = &track {
                        self.playing_track.set(t.id);
                        self.duration.set(t.duration);
                        self.seek.set_range(0.0, t.duration.max(1.0));
                        self.win.set_title(Some(&format!("{} - {} - barfoo", t.artist, t.display_title())));
                    }
                    *self.now.borrow_mut() = track;
                    *self.info.borrow_mut() = info;
                    self.error.borrow_mut().clear();
                    self.paused.set(false);
                    last_pos = Some(0.0);
                }
                Event::Position(p) => last_pos = Some(p),
                Event::Paused(p) => self.paused.set(p),
                Event::Stopped => {
                    self.playing.set(None);
                    self.playing_track.set(0);
                    *self.now.borrow_mut() = None;
                    self.paused.set(false);
                    self.seek.set_value(0.0);
                    self.win.set_title(Some("barfoo"));
                    self.set_status(None);
                    last_pos = None;
                }
                Event::Output(name) => self.status.set_text(&format!("Stopped | output: {name}")),
                Event::Phone(p) => *self.phone.borrow_mut() = p,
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

/// The visible column heading widgets with their left edge and width, in view order.
fn header_title_widgets(view: &gtk::ColumnView) -> Option<Vec<(gtk::Widget, f64, f64)>> {
    let mut child = view.first_child();
    while let Some(c) = child {
        if c.css_name() == "header" {
            let mut out = Vec::new();
            let mut t = c.first_child();
            while let Some(title) = t {
                if title.is_visible() {
                    if let Some(b) = title.compute_bounds(view) {
                        out.push((title.clone(), b.x() as f64, b.width() as f64));
                    }
                }
                t = title.next_sibling();
            }
            return Some(out);
        }
        child = c.next_sibling();
    }
    None
}

/// The column headings' places along the header (left edge and width, view order, visible
/// columns only) and the header's height.
fn header_titles(view: &gtk::ColumnView) -> Option<(Vec<(f64, f64)>, f64)> {
    let mut child = view.first_child();
    while let Some(c) = child {
        if c.css_name() == "header" {
            let mut out = Vec::new();
            let mut t = c.first_child();
            while let Some(title) = t {
                if title.is_visible() {
                    if let Some(b) = title.compute_bounds(view) {
                        out.push((b.x() as f64, b.width() as f64));
                    }
                }
                t = title.next_sibling();
            }
            return Some((out, c.height() as f64));
        }
        child = c.next_sibling();
    }
    None
}

/// The column chooser's groups, each a column of check boxes.
const COLUMN_GROUPS: [&[&str]; 5] = [
    &["artist", "album_artist", "track_artist", "artist_album", "year", "album", "disc", "track", "disc_track", "title", "title_artist"],
    &["genre", "composer", "comment", "duration"],
    &["codec", "bitrate", "bits", "rate", "channels"],
    &["track_gain", "track_peak", "album_gain", "album_peak"],
    &["filename", "path", "size", "album_art"],
];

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
    "fo-move", "fo-rename", "delete-files", "file-ops", "rg-tracks", "rg-album", "rg-tags", "rg-folders",
    "rg-remove", "auto-track", "format-fields", "fill-values", "optimize", "minimize", "rewrite-tags", "remove-tags",
    "sanitize", "optimize-mp4", "rebuild-mp3", "remove-pictures", "fo-copy", "reload-info",
];

/// The actions the right-click menu greys out when the selection can't take them.
const BY_SELECTION: &[&str] = &[
    "optimize-mp4", "rebuild-mp3", "optimize", "minimize", "rewrite-tags", "remove-tags", "sanitize", "remove-pictures",
    "rg-remove", "auto-track", "format-fields", "fill-values", "mb-lookup", "properties", "rg-tracks", "rg-tags",
    "rg-folders", "rg-album", "fo-move", "fo-copy", "fo-rename", "file-ops",
];

/// The right-click menu, laid out as foobar2000's file commands.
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
    let mut tracks = vec![("Send to playlist…", "app.send-to-playlist")];
    if !read_only {
        tracks.push(("Remove from playlist", "app.remove-selected"));
    }
    tracks.extend([("Open containing folder", "app.open-folder"), ("Properties", "app.properties")]);
    if read_only {
        // Converting writes new files only, so it stays, without the File Operations menu it is in.
        tracks.push(("Convert…", "app.convert"));
    }
    menu.append_section(None, &section(&tracks));
    let groups = gio::Menu::new();
    let sub = |label: &str, sections: &[&[(&str, &str)]]| {
        let m = gio::Menu::new();
        for s in sections {
            m.append_section(None, &section(s));
        }
        groups.append_submenu(Some(label), &m);
    };
    let settings = section(&[("Settings…", "app.settings")]);
    if read_only {
        // Read only: no File Operations, ReplayGain, Tagging or Utilities at all.
        menu.append_section(None, &settings);
        return menu;
    }
    sub("File Operations", &[&[
        ("Convert…", "app.convert"),
        ("Copy…", "app.fo-copy"),
        ("Move…", "app.fo-move"),
        ("Rename…", "app.fo-rename"),
        ("Delete…", "app.delete-files"),
    ]]);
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
    ], &[
        ("Rewrite file tags", "app.rewrite-tags"),
        ("Remove tags from file(s)…", "app.remove-tags"),
        ("Reload info from file(s)", "app.reload-info"),
        ("Sanitize tags…", "app.sanitize"),
        ("Copy name(s)", "app.copy-names"),
    ], &[
        ("Look up on MusicBrainz…", "app.mb-lookup"),
    ]]);
    sub("Utilities", &[&[
        ("Optimize file layout", "app.optimize"),
        ("Optimize file layout + minimize file size", "app.minimize"),
        ("Optimize MP4 layout", "app.optimize-mp4"),
        ("Rebuild MP3 stream", "app.rebuild-mp3"),
        ("Remove all pictures…", "app.remove-pictures"),
    ]]);
    menu.append_section(None, &groups);
    menu.append_section(None, &settings);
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
    let outputs = Choice::all();
    let output = gtk::DropDown::builder().model(&output_model(&outputs)).build();
    output.set_tooltip_text(Some("Output"));
    output.set_valign(gtk::Align::Center);
    let start = Out::from_env().unwrap_or(Out::PipeWire);
    output.set_selected(outputs.iter().rposition(|c| c.out == start).unwrap_or(0) as u32);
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
         /* Playlist and Settings tabs drawn as folder tabs: rounded top corners, a little apart. */
         notebook.folders > header { padding-top: 4px; }
         /* Column drag: where it will land, and the heading being dragged. */
         columnview header button.drop-left { box-shadow: inset 3px 0 0 0 #3daee9; }
         columnview header button.drop-right { box-shadow: inset -3px 0 0 0 #3daee9; }
         columnview header button.dragging { opacity: 0.45; }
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
    // The toolbar and status bar give the same menu (anywhere but a track).
    let bar_clicks: Vec<gtk::GestureClick> = (0..2).map(|_| gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build()).collect();
    // Breathing room between the playback bar and the tabs.
    notebook.set_margin_top(8);
    notebook.set_vexpand(true);

    let status = gtk::Label::new(Some("Stopped"));
    status.set_xalign(0.0);
    status.set_margin_start(6);
    status.set_margin_top(2);
    status.set_margin_bottom(2);
    status.set_ellipsize(pango::EllipsizeMode::End);
    status.set_hexpand(true);
    // Background work (the track-details refresh) reports here, beside the playback status.
    let progress = gtk::Label::new(None);
    progress.set_xalign(1.0);
    progress.set_margin_end(8);
    progress.add_css_class("dim-label");
    let problems = problems::Indicator::new();
    let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    status_row.append(&status);
    status_row.append(&progress);
    status_row.append(&problems.button);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&toolbar);
    root.append(&notebook);
    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    root.append(&status_row);
    toolbar.add_controller(bar_clicks[0].clone());
    status_row.add_controller(bar_clicks[1].clone());
    win.set_child(Some(&root));

    let (scan_tx, scan_rx) = channel();
    // Columns chosen last time (ids that still exist), or the default set.
    let db_columns: Option<Vec<String>> = db
        .setting("ui.columns")
        .map(|v| v.split(',').filter(|id| crate::columns::by_id(id).is_some()).map(String::from).collect::<Vec<_>>())
        .filter(|v| !v.is_empty());
    let ui = Rc::new(Ui {
        win: win.clone(),
        notebook,
        status,
        progress,
        problems,
        refresh_text: RefCell::new(String::new()),
        reading: Cell::new(false),
        scans: RefCell::new(Vec::new()),
        seek: seek.clone(),
        tabs: RefCell::new(Vec::new()),
        db: RefCell::new(db),
        player: Player::new(crate::config::device(), crate::config::BUFFER_MS),
        scan_tx,
        scan_rx,
        playing: Cell::new(None),
        now: RefCell::new(None),
        queue_list: Cell::new(None),
        playing_track: Rc::new(Cell::new(0)),
        info: RefCell::new(String::new()),
        duration: Cell::new(0.0),
        paused: Cell::new(false),
        output: output.clone(),
        outputs: RefCell::new(outputs),
        refilling: Cell::new(false),
        gain: gain.clone(),
        volume: volume.clone(),
        mute: mute.clone(),
        volume_sync: Cell::new(false),
        amp_volume: Cell::new(None),
        volume_touched: Cell::new(None),
        shuffle: shuffle.clone(),
        calls: remote::start(),
        rev: Cell::new(1),
        error: RefCell::new(String::new()),
        phone: RefCell::new(None),
        unscrolled: RefCell::new(Default::default()),
        read_only: Cell::new(false),
        art: artview::Art::new(),
        reordering: Cell::new(false),
        visible_columns: RefCell::new(
            db_columns.unwrap_or_else(|| crate::columns::DEFAULT.iter().map(|s| s.to_string()).collect()),
        ),
    });

    for g in &bar_clicks {
        let weak = Rc::downgrade(&ui);
        g.connect_pressed(move |g, _, x, y| {
            let (Some(ui), Some(w)) = (weak.upgrade(), g.widget()) else { return };
            let Some(i) = ui.current_tab() else { return };
            let id = ui.tabs.borrow()[i].id;
            g.set_state(gtk::EventSequenceState::Claimed);
            ui.playlist_menu(id, &w, x, y);
        });
    }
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
    action("refresh-playlist", &["F5"], Box::new(|ui| ui.refresh_playlist()));
    {
        let a = gio::SimpleAction::new("art-choose", Some(glib::VariantTy::STRING));
        let u = ui.clone();
        a.connect_activate(move |_, v| {
            if let Some(t) = v.and_then(|v| v.get::<String>()) {
                u.art_choose(&t);
            }
        });
        app.add_action(&a);
    }
    // One ticked action per column, for the column-headings menu.
    for c in crate::columns::ALL {
        let shown = ui.visible_columns.borrow().iter().any(|v| v == c.id);
        let a = gio::SimpleAction::new_stateful(&format!("col-{}", c.id), None, &shown.to_variant());
        let (u, id) = (ui.clone(), c.id);
        a.connect_activate(move |a, _| {
            let on = !a.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            if u.set_column_visible(id, on) {
                a.set_state(&on.to_variant());
            }
        });
        app.add_action(&a);
    }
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
    action("decode-log", &[], Box::new(|ui| settings::open(ui, true)));
    action("settings", &[], Box::new(|ui| settings::open(ui, false)));
    action("mb-lookup", &[], Box::new(|ui| lookup::open(ui)));
    action("optimize", &[], Box::new(|ui| actions::optimize(ui, false)));
    action("minimize", &[], Box::new(|ui| actions::optimize(ui, true)));
    action("rewrite-tags", &[], Box::new(|ui| actions::rewrite_tags(ui)));
    action("remove-tags", &[], Box::new(|ui| actions::remove_tags(ui)));
    action("reload-info", &[], Box::new(|ui| actions::reload_info(ui)));
    action("sanitize", &[], Box::new(|ui| actions::sanitize(ui)));
    action("copy-names", &["<Ctrl>c"], Box::new(|ui| actions::copy_names(ui)));
    action("optimize-mp4", &[], Box::new(|ui| actions::format_tidy(ui, &["m4a", "mp4"], "Optimizing MP4 layout")));
    action("rebuild-mp3", &[], Box::new(|ui| actions::rebuild_mp3(ui)));
    action("remove-pictures", &[], Box::new(|ui| actions::remove_pictures(ui)));
    action("play", &[], Box::new(|ui| ui.play()));
    action("pause", &[], Box::new(|ui| ui.player.send(Cmd::TogglePause)));
    action("stop", &[], Box::new(|ui| ui.player.send(Cmd::Stop)));
    action("prev", &[], Box::new(|ui| ui.player.send(Cmd::Prev)));
    action("next", &[], Box::new(|ui| ui.player.send(Cmd::Next)));
    let u = ui.clone();
    output.connect_selected_notify(move |_| u.output_changed());
    let u = ui.clone();
    shuffle.connect_toggled(move |b| {
        u.player.send(Cmd::Shuffle(b.is_active()));
        u.db.borrow().set_setting("ui.shuffle", if b.is_active() { "1" } else { "0" });
    });

    // Last session's choices. BARFOO_OUTPUT, when set, still decides the output.
    let saved = |k: &str| ui.db.borrow().setting(k);
    if std::env::var("BARFOO_OUTPUT").is_err() {
        // Saved by name; a save of 0 (HDMI) or 1 (DLNA) is read too.
        let o = saved("ui.output").and_then(|v| Out::from_key(&v).or(match v.as_str() { "1" => Some(Out::Dlna), "0" => Some(Out::Hdmi), _ => None }));
        if let Some(o) = o {
            let last = saved("ui.output.device");
            if !(o == Out::Dlna && ui.choose_output(|c| c.device.is_some() && c.device.as_ref().map(|d| &d.id) == last.as_ref())) {
                let _ = if o == Out::Dlna { ui.choose_dlna() } else { ui.choose_output(|c| c.out == o) };
            }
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
        gain.set_sensitive(ui.choice().out == Out::PipeWire);
        let dlna = ui.choice().out == Out::Dlna;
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
            // The window goes first; the database is tidied after.
            w.set_visible(false);
            match db.housekeeping() {
                Ok(done) => eprintln!("barfoo: database: {done}"),
                Err(e) => eprintln!("barfoo: database housekeeping: {e:#}"),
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
    ui.fill_details();
    win.present();
    ui.resume();
}

const APP_ID: &str = "org.barfoo.Player";
#[cfg(not(windows))]
const ICON: &str = include_str!("../assets/barfoo.svg");

/// Started from Explorer, barfoo.exe gets a console of its own (it is also the command-line
/// program): close that. One shared with a shell is left alone.
#[cfg(windows)]
fn leave_console() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    unsafe {
        if GetConsoleProcessList(&mut [0; 2]) == 1 {
            let _ = FreeConsole();
        }
    }
}

/// Put the icon and a launcher entry where the desktop looks for them. On Wayland a window's
/// icon comes from the launcher entry matching its application id, so this is what makes the
/// walrus show up in the task bar and window list.
#[cfg(not(windows))]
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
    #[cfg(windows)]
    leave_console();
    #[cfg(not(windows))]
    install_desktop_entry();
    let app = gtk::Application::builder().application_id(APP_ID).build();
    // Launching barfoo again activates the running copy: bring its window forward rather than
    // building a second one (which would also open the remote-control port a second time).
    app.connect_activate(|app| match app.windows().first() {
        Some(w) => w.present(),
        None => build(app),
    });
    app.run_with_args::<&str>(&[]);
}
