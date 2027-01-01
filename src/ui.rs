//! GTK4 interface in the DeaDBeeF / foobar2000 mould: transport row with seek bar,
//! tabbed playlists with columns, status bar.

use crate::db::Db;
use crate::engine::{Cmd, Event, Gain, Out, Player};
use crate::remote::{self, Call};
use serde_json::json;
use crate::track::{fmt_time, Track};
use crate::vfs::Fate;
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
mod channels;
#[cfg(any(windows, target_os = "macos", test))]
mod handover;
mod search;
mod dialogs;
mod isoload;
mod settings;
mod lookup;
mod parts;
mod profiler;
mod problems;
mod versions;

use parts::{label, margins, name_row, plural, window};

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
    /// Work on files under way (`begin_job`): alive as long as it isn't finished, with its Cancel.
    jobs: RefCell<Vec<(std::rc::Weak<()>, Arc<std::sync::atomic::AtomicBool>)>>,
    /// The window was asked to close while there was such work (`may_close`).
    closing: Cell<Closing>,
    /// Decode problems: a warning in the status bar while there are new ones.
    problems: problems::Indicator,
    /// What the playlist refresh says in the progress label (adds report beside it).
    refresh_text: RefCell<String>,
    /// Folders being added, for the progress label.
    scans: RefCell<Vec<Arc<crate::scan::Progress>>>,
    seek: gtk::Scale,
    tabs: RefCell<Vec<Tab>>,
    db: RefCell<Db>,
    /// Until all saved rows are in place, don't edit the lists or overwrite the saved view.
    playlists_ready: Cell<bool>,
    /// Saves sorted orders in the background.
    order: crate::db::OrderSaver,
    player: Player,
    scan_tx: Sender<(i64, Vec<Track>)>,
    scan_rx: Receiver<(i64, Vec<Track>)>,
    /// Discs being added that have several versions, for asking which to add.
    offer_tx: Sender<crate::scan::Offer>,
    offer_rx: Receiver<crate::scan::Offer>,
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
    /// Volume per channel of the track playing (local PCM output only).
    channels: Rc<channels::Channels>,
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

#[derive(Clone, Copy, PartialEq)]
enum Closing {
    No,
    /// The user is being asked what to do.
    Asked,
    /// The window closes as soon as the files under way are finished.
    Stopping,
}

/// barfoo.xml of files with cue-sheet tracks, read once per file.
type Sidecars = std::collections::HashMap<String, Option<crate::metabase::Metabase>>;

/// `db::renewed`, with what a file's barfoo.xml says of its cue-sheet tracks on top (the file read alone is one track).
fn renewed(t: &Track, batch: &std::collections::HashMap<String, Vec<Track>>, xml: &mut Sidecars) -> Option<Track> {
    let mut new = crate::db::renewed(t, batch)?;
    if t.subtrack > 0 && crate::metabase::sidecar(&t.path) && !batch[&t.path].iter().any(|n| n.subtrack == t.subtrack) {
        if let Some(mb) = xml.entry(t.path.clone()).or_insert_with(|| crate::metabase::load(&t.path)) {
            mb.apply(&mut new);
        }
    }
    Some(new)
}

fn track_of(obj: &glib::Object) -> Arc<Track> {
    obj.downcast_ref::<glib::BoxedAnyObject>().unwrap().borrow::<Arc<Track>>().clone()
}

/// The tracks of a playlist, from the top.
fn tracks_of(store: &gio::ListStore) -> impl Iterator<Item = Arc<Track>> + '_ {
    (0..store.n_items()).filter_map(|i| store.item(i)).map(|o| track_of(&o))
}

/// The rows of a playlist whose tracks are so.
fn rows_where(store: &gio::ListStore, is: impl Fn(&Track) -> bool) -> Vec<u32> {
    (0..store.n_items()).filter(|&r| store.item(r).is_some_and(|o| is(&track_of(&o)))).collect()
}

/// Remove these rows, which are in order: from the end, those that follow each other together, as the list tells of each change by itself.
fn take_out(store: &gio::ListStore, rows: &[u32]) {
    for run in rows.chunk_by(|a, b| a + 1 == *b).rev() {
        store.splice(run[0], run.len() as u32, &[] as &[glib::Object]);
    }
}

/// How fast files are read, for the progress label.
fn pace(at_once: usize, rate: f64) -> String {
    let speed = if rate > 0.0 { format!(" · {rate:.0} files/s") } else { String::new() };
    format!("{at_once} file{} at a time{speed}", plural(at_once))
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
    all.iter().map(Choice::label).collect()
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

    /// Only the controls that do something at this output can be used.
    fn offer_controls(&self, out: Out) {
        self.gain.set_sensitive(out == Out::PipeWire);
        self.volume.set_sensitive(out == Out::Dlna);
        self.mute.set_sensitive(out == Out::Dlna);
        self.channels.set_available(matches!(out, Out::Hdmi | Out::PipeWire));
    }

    fn output_changed(&self) {
        if self.refilling.get() {
            return;
        }
        let c = self.choice();
        self.offer_controls(c.out);
        if let Some(d) = &c.device {
            self.player.send(Cmd::Renderer(d.clone()));
            self.db.borrow().set_setting("ui.output.device", &d.id);
            // Also for runs without a window, and for the companion app's "DLNA amp".
            if crate::config::settings().dlna_renderer != d.name {
                let _ = crate::config::change(|s| s.dlna_renderer = d.name.clone());
            }
        }
        self.player.send(Cmd::Output(c.out));
        // The phone output lasts only while the app is there to play: not kept for next time.
        if c.out != Out::Phone {
            self.db.borrow().set_setting("ui.output", c.out.key());
        }
    }

    fn add_tab(self: &Rc<Self>, id: i64, name: &str) {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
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
                for (i, (_, left, width)) in titles.iter().enumerate() {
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
                let Some((titles, _)) = header_titles(&v) else { return };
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
                for (t, _, _) in header_titles(&v).into_iter().flat_map(|(titles, _)| titles) {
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
                let to = titles.iter().position(|(_, l, w)| x < l + w).unwrap_or(titles.len().saturating_sub(1));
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
            ui.scans.borrow_mut().push(crate::scan::spawn(paths, id, ui.scan_tx.clone(), Some(ui.offer_tx.clone())));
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

    /// Read the visible list first. Keep only a few batches ahead of GTK, so a large
    /// playlist never needs a second full copy and closing the window stops the reader.
    fn load_playlists(self: &Rc<Self>, app: &gtk::Application, root: gtk::Box) -> glib::SourceId {
        let mut ids: Vec<_> = self.tabs.borrow().iter().map(|t| t.id).collect();
        if let Some(i) = self.current_tab() {
            ids.swap(0, i);
        }
        enum Load {
            Rows(i64, Vec<Arc<Track>>),
            Done(anyhow::Result<()>),
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(8);
        std::thread::spawn(move || {
            let result = Db::open().and_then(|db| db.track_batches(&ids, |id, batch| {
                tx.send(Load::Rows(id, batch))?;
                Ok(())
            }));
            let _ = tx.send(Load::Done(result));
        });

        // Disable shortcuts as well as the widgets. Quit remains available throughout.
        let actions: Vec<_> = app.list_actions().into_iter()
            .filter(|name| name != "quit" && app.is_action_enabled(name))
            .filter_map(|name| app.lookup_action(&name).and_downcast::<gio::SimpleAction>())
            .collect();
        for action in &actions {
            action.set_enabled(false);
        }
        root.set_sensitive(false);
        self.progress.set_text("Loading playlists…");
        let ui = self.clone();
        let mut seen = std::collections::HashSet::new();
        let mut paths = Vec::new();
        let mut count = 0usize;
        glib::timeout_add_local(Duration::from_millis(5), move || {
            use std::sync::mpsc::TryRecvError;
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_millis(5) {
                let message = match rx.try_recv() {
                    Ok(message) => message,
                    Err(TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(TryRecvError::Disconnected) => Load::Done(Err(anyhow::anyhow!("playlist reader stopped"))),
                };
                let (id, batch) = match message {
                    Load::Rows(id, batch) => (id, batch),
                    Load::Done(result) => {
                        // A failed or interrupted read must never expose a partial list for editing.
                        if let Err(e) = result {
                            let error = format!("Could not load playlists: {e:#}");
                            ui.progress.set_text(&error);
                            eprintln!("barfoo: {error}");
                            return glib::ControlFlow::Break;
                        }
                        ui.playlists_ready.set(true);
                        ui.progress.set_text("");
                        for action in &actions {
                            action.set_enabled(true);
                        }
                        root.set_sensitive(true);
                        ui.restore_scroll();
                        ui.refresh_paths(std::mem::take(&mut paths), "Updating track details", None);
                        ui.resume();
                        return glib::ControlFlow::Break;
                    }
                };
                count += batch.len();
                let items: Vec<_> = batch.into_iter().map(|t| {
                    // Older entries need their missing column data filled in from the file.
                    if t.bitrate == 0 && seen.insert(t.path.clone()) {
                        paths.push(t.path.clone());
                    }
                    glib::BoxedAnyObject::new(t)
                }).collect();
                let tabs = ui.tabs.borrow();
                let tab = tabs.iter().find(|t| t.id == id).unwrap();
                tab.store.extend_from_slice(&items);
                ui.progress.set_text(&format!("Loading playlists… {count} tracks"));
            }
            glib::ControlFlow::Continue
        })
    }

    /// Playlist menu > Refresh playlist: read every file in the playlist again, and drop the
    /// entries of those that are gone.
    fn refresh_playlist(self: &Rc<Self>) {
        let Some(i) = self.current_tab() else { return };
        let mut seen = std::collections::HashSet::new();
        let (playlist, paths): (i64, Vec<String>) = {
            let tabs = self.tabs.borrow();
            let paths = tracks_of(&tabs[i].store).map(|t| t.path.clone()).filter(|p| seen.insert(p.clone())).collect();
            (tabs[i].id, paths)
        };
        self.refresh_paths(paths, "Refreshing playlist", Some(playlist));
    }

    /// Read these files again in the background, the number of parallel reads tuned as it
    /// goes, and fill in their rows and saved entries in batches; progress in the status bar.
    /// The playlist `prune` then loses its entries for files that are gone, but not for those
    /// whose drive may only be disconnected.
    fn refresh_paths(self: &Rc<Self>, paths: Vec<String>, what: &'static str, prune: Option<i64>) {
        if paths.is_empty() {
            return;
        }
        let total = paths.len();
        let queue = Arc::new(std::sync::Mutex::new(paths));
        let (tx, rx) = channel::<(String, Option<Vec<Track>>, Fate)>();
        // Up to MAX readers; only the first `active` work. The number is tuned as it goes.
        use crate::readers::MAX;
        let begin = crate::readers::start(queue.lock().unwrap().iter().map(String::as_str));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(begin));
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
                    Ok(Ok(tracks)) => Some(tracks),
                    // Nothing that can be played, or only out of reach at the moment?
                    Ok(Err(_)) => crate::vfs::File::open(&p).is_ok().then(Vec::new),
                    Err(e) => {
                        crate::errlog::report(&p, &format!("not read again: barfoo failed reading it ({})", crate::errlog::panic_text(&*e)));
                        Some(Vec::new())
                    }
                };
                let fate = if prune.is_some() { crate::vfs::fate(&p) } else { Fate::There };
                if tx.send((p, fresh, fate)).is_err() {
                    return;
                }
            });
        }
        drop(tx);
        let weak = Rc::downgrade(self);
        let mut done = 0usize;
        let mut tuner = crate::readers::Tuner::new();
        let mut rate_shown = 0.0f64;
        let mut gone = std::collections::HashSet::new();
        let mut out_of_reach = std::collections::HashSet::new();
        glib::timeout_add_local(Duration::from_millis(700), move || {
            let Some(ui) = weak.upgrade() else { return glib::ControlFlow::Break };
            let mut batch: std::collections::HashMap<String, Vec<Track>> = std::collections::HashMap::new();
            let mut finished = false;
            loop {
                match rx.try_recv() {
                    Ok((p, fresh, fate)) => {
                        done += 1;
                        if fate == Fate::Gone {
                            gone.insert(p.clone());
                        } else if fate == Fate::OutOfReach {
                            out_of_reach.insert(p.clone());
                        }
                        if let Some(fresh) = fresh {
                            batch.insert(p, fresh);
                        }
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
                let report = prune.map(|playlist| ui.prune(playlist, &gone, &out_of_reach)).unwrap_or_default();
                *ui.refresh_text.borrow_mut() = report.clone();
                ui.show_progress();
                if !report.is_empty() {
                    // Shown for a while, unless another refresh has begun to report.
                    let weak = weak.clone();
                    glib::timeout_add_local_once(Duration::from_secs(15), move || {
                        if let Some(ui) = weak.upgrade().filter(|ui| *ui.refresh_text.borrow() == report) {
                            ui.refresh_text.borrow_mut().clear();
                        }
                    });
                }
                // Rows on screen were updated in place: have them drawn again. The player gets the
                // new details too.
                for tab in ui.tabs.borrow().iter() {
                    let n = tab.store.n_items();
                    tab.store.items_changed(0, n, n);
                    if ui.plays(tab.id) {
                        ui.sync_queue(tab);
                    }
                }
                return glib::ControlFlow::Break;
            }
            if let Some(rate) = tuner.update(done, &active) {
                rate_shown = rate;
            }
            let n = active.load(std::sync::atomic::Ordering::Relaxed);
            *ui.refresh_text.borrow_mut() = format!("{what}: {} of {total} left · {}", total - done, pace(n, rate_shown));
            ui.show_progress();
            glib::ControlFlow::Continue
        });
    }

    /// Remove a playlist's entries for the files that are `gone`. Returns what to say of it, and of
    /// those kept that are out of reach.
    fn prune(&self, playlist: i64, gone: &std::collections::HashSet<String>, out_of_reach: &std::collections::HashSet<String>) -> String {
        let Ok(i) = self.tab_index(playlist) else { return String::new() };
        let rows = |of: &std::collections::HashSet<String>| rows_where(&self.tabs.borrow()[i].store, |t| of.contains(&t.path));
        let (dead, kept) = (rows(gone), rows(out_of_reach).len());
        let entries = |n: usize| if n == 1 { "1 entry".to_string() } else { format!("{n} entries") };
        let mut said = Vec::new();
        if !dead.is_empty() {
            said.push(format!("Removed {} for missing files", entries(dead.len())));
            self.remove_rows(i, Some(dead));
        }
        if kept > 0 {
            said.push(format!("Kept {} whose drive or folder can't be reached", entries(kept)));
        }
        said.join(" · ")
    }

    /// Many files' fresh information at once: one pass over the playlists, one transaction.
    /// Rows are updated in place, so selection and scroll position stay as they are while
    /// this runs; rows on screen show the new details when next drawn.
    fn apply_reprobe_batch(&self, batch: &std::collections::HashMap<String, Vec<Track>>) {
        if batch.is_empty() {
            return;
        }
        // barfoo.xml of files with cue-sheet tracks, read once per file.
        let mut xml = Sidecars::new();
        let mut save: Vec<Track> = Vec::new();
        let mut saved = std::collections::HashSet::new();
        for tab in self.tabs.borrow().iter() {
            for i in 0..tab.store.n_items() {
                let Some(obj) = tab.store.item(i) else { continue };
                let Some(boxed) = obj.downcast_ref::<glib::BoxedAnyObject>() else { continue };
                let Some(t) = renewed(&boxed.borrow::<Arc<Track>>(), batch, &mut xml) else { continue };
                if saved.insert((t.path.clone(), t.subtrack)) {
                    save.push(t.clone());
                }
                *boxed.borrow_mut::<Arc<Track>>() = Arc::new(t);
            }
        }
        let _ = self.db.borrow_mut().update_meta_many(&save);
        self.changed();
    }

    /// Work on files begins: keep what is returned until it is over, so that barfoo doesn't close in the middle of a file. `cancel` stops it.
    fn begin_job(&self, cancel: &Arc<std::sync::atomic::AtomicBool>) -> Rc<()> {
        let job = Rc::new(());
        self.jobs.borrow_mut().push((Rc::downgrade(&job), cancel.clone()));
        job
    }

    fn jobs_running(&self) -> bool {
        self.jobs.borrow_mut().retain(|(job, _)| job.strong_count() > 0);
        !self.jobs.borrow().is_empty()
    }

    /// May the window close now? While files are worked on the user is asked first, and the window closes once the one under way is finished. As
    /// that may never be where a share doesn't answer, closing the window again offers not to wait.
    fn may_close(self: &Rc<Self>) -> bool {
        if !self.jobs_running() {
            return true;
        }
        let stopping = match self.closing.replace(Closing::Asked) {
            Closing::Asked => return false,
            before => before == Closing::Stopping,
        };
        let (message, detail, buttons) = if stopping {
            ("barfoo is still finishing a file.", "If it closes now, that file may be left unfinished.", ["Wait", "Close now"])
        } else {
            let detail = "Closing it stops that, once the file under way is finished. The other files stay as they are.";
            ("barfoo is still working on files.", detail, ["Keep working", "Stop and close"])
        };
        let d = gtk::AlertDialog::builder()
            .message(message)
            .detail(detail)
            .buttons(buttons)
            .cancel_button(0)
            .default_button(0)
            .modal(true)
            .build();
        let ui = self.clone();
        d.choose(Some(&self.win), gio::Cancellable::NONE, move |answer| {
            if answer != Ok(1) {
                return ui.closing.set(if stopping { Closing::Stopping } else { Closing::No });
            }
            if stopping {
                ui.jobs.borrow_mut().clear();
                return ui.win.close();
            }
            ui.closing.set(Closing::Stopping);
            for (_, cancel) in ui.jobs.borrow().iter() {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            *ui.refresh_text.borrow_mut() = "Finishing the file under way, then barfoo closes".to_string();
            glib::timeout_add_local(Duration::from_millis(100), move || {
                if ui.jobs_running() {
                    return glib::ControlFlow::Continue;
                }
                ui.win.close();
                glib::ControlFlow::Break
            });
        });
        false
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
            self.player.send(Cmd::Seek(id, pos));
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
        if let Some(id) = self.current_id() {
            let id = id.to_string();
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
        if let Some(id) = self.current_id() {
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
        let tabs = self.tabs.borrow();
        let Some(adj) = tabs.iter().find(|t| t.id == id).and_then(Self::scroller) else { return };
        let Some(target) = self.db.borrow().setting(&format!("ui.scroll.{id}")).and_then(|v| v.parse::<f64>().ok()).filter(|t| *t > 0.0) else { return };
        let mut tries = 0;
        glib::timeout_add_local(Duration::from_millis(100), move || {
            tries += 1;
            // Asking for the position makes the list lay out further down.
            let end = adj.upper() - adj.page_size();
            adj.set_value(target.min(end));
            if end >= target || tries > 50 { glib::ControlFlow::Break } else { glib::ControlFlow::Continue }
        });
    }

    /// A command of the menus and keyboard shortcuts.
    fn action(&self, name: &str) -> Option<gio::SimpleAction> {
        self.win.application().and_then(|app| app.lookup_action(name)).and_downcast()
    }

    fn enable(&self, name: &str, on: bool) {
        if let Some(a) = self.action(name) {
            a.set_enabled(on);
        }
    }

    /// Open a menu at a place in a widget. It is anchored to the whole playlist area, so it has the
    /// window's room to open in and isn't squeezed by a small tab label.
    fn popup_at(&self, pop: &impl IsA<gtk::Popover>, widget: &gtk::Widget, x: f64, y: f64) {
        let pop: &gtk::Popover = pop.upcast_ref();
        let at = gtk::graphene::Point::new(x as f32, y as f32);
        let at = widget.compute_point(&self.notebook, &at).unwrap_or(at);
        pop.set_parent(&self.notebook);
        pop.set_has_arrow(false);
        pop.set_position(gtk::PositionType::Bottom);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(at.x() as i32, at.y() as i32, 1, 1)));
        pop.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        pop.popup();
    }

    /// Right-click on a row: make sure it is part of the selection, then offer the actions.
    fn context_menu(self: &Rc<Self>, playlist: i64, pos: u32, widget: &gtk::Widget, x: f64, y: f64) {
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
        let has_ext = |e: &[&str]| sel.iter().any(|t| crate::tags::writable(t) && e.contains(&crate::tags::ext(&t.path).as_str()));
        self.enable("optimize-mp4", has_ext(&["m4a", "mp4"]));
        self.enable("rebuild-mp3", has_ext(&["mp3"]));
        // Changing the file itself needs a file; tags and ReplayGain also work for disc-image
        // tracks, through the XML beside the image.
        for a in ["optimize", "minimize", "rewrite-tags", "remove-tags", "sanitize", "remove-pictures"] {
            self.enable(a, writable > 0);
        }
        for a in ["rg-remove", "auto-track", "format-fields", "fill-values", "mb-lookup", "properties", "rg-tracks", "rg-tags", "rg-folders"] {
            self.enable(a, taggable > 0);
        }
        self.enable("rg-album", taggable > 1);
        for a in ["fo-move", "fo-copy", "fo-rename", "file-ops"] {
            self.enable(a, plain > 0);
        }
        if self.read_only.get() {
            self.apply_mode();
        }
        // Nested: submenus open beside the menu, as on the desktop, and each is sized to its own
        // items (the default sliding style squeezes the top level into a scrolled box).
        let pop = gtk::PopoverMenu::from_model_full(&menu, gtk::PopoverMenuFlags::NESTED);
        let (weak, read_only) = (Rc::downgrade(self), self.read_only.get());
        pop.connect_closed(move |_| {
            // The greying out was for this selection: the keyboard shortcuts work on whatever
            // is selected next, within what the playlist's mode allows.
            let Some(ui) = weak.upgrade() else { return };
            for name in BY_SELECTION {
                ui.enable(name, !(read_only && WRITE_ACTIONS.contains(name)));
            }
        });
        self.popup_at(&pop, widget, x, y);
    }

    /// Playlist entries for files that are gone.
    fn remove_paths(&self, paths: &std::collections::HashSet<String>) {
        let tabs = self.tabs.borrow();
        for tab in tabs.iter() {
            let gone = rows_where(&tab.store, |t| paths.contains(&t.path));
            take_out(&tab.store, &gone);
            if !gone.is_empty() && self.plays(tab.id) {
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
        let (xml, save) = (RefCell::new(Sidecars::new()), RefCell::new(std::collections::HashMap::new()));
        self.update_tracks(|t| {
            let new = renewed(t, fresh, &mut xml.borrow_mut())?;
            save.borrow_mut().entry((new.path.clone(), new.subtrack)).or_insert_with(|| new.clone());
            Some(new)
        });
        let mut save = save.into_inner();
        // Rows that aren't in a tab, as while the playlists are still being read.
        for t in fresh.values().flatten().filter(|t| t.duration > 0.0) {
            save.entry((t.path.clone(), t.subtrack)).or_insert_with(|| Track { bitrate: t.bitrate.max(1), ..t.clone() });
        }
        let save: Vec<Track> = save.into_values().collect();
        let _ = self.db.borrow_mut().update_meta_many(&save);
    }

    /// Enable or disable the commands that change existing files, by the playlist mode (so
    /// their keyboard shortcuts follow it too).
    fn apply_mode(&self) {
        for name in WRITE_ACTIONS {
            self.enable(name, !self.read_only.get());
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
        add.append(Some("Open playlist file (.m3u, .fpl, .xml)…"), Some("app.open-m3u"));
        add.append(Some("Clear playlist"), Some("app.clear"));
        add.append(Some("Clear playlist on close"), Some("app.clear-on-close"));
        if let Some(a) = self.action("clear-on-close") {
            a.set_state(&self.db.borrow().clears_on_close(playlist).to_variant());
        }
        menu.append_section(None, &add);
        let settings = gio::Menu::new();
        settings.append(Some("Settings…"), Some("app.settings"));
        menu.append_section(None, &settings);
        let pop = gtk::PopoverMenu::from_model_full(&menu, gtk::PopoverMenuFlags::NESTED);
        self.popup_at(&pop, widget, x, y);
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
        let weak = Rc::downgrade(self);
        pop.connect_closed(move |_| {
            let Some(ui) = weak.upgrade() else { return };
            let wanted = pending.borrow().clone();
            // Show the new ones first, so hiding can't leave no column at all.
            for (id, on) in wanted.iter().filter(|(_, on)| *on).chain(wanted.iter().filter(|(_, on)| !*on)) {
                let now = ui.visible_columns.borrow().iter().any(|v| v == id);
                if now != *on {
                    ui.set_column_visible(id, *on);
                }
            }
        });
        self.popup_at(&pop, widget, x, y);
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
    fn set_column_visible(&self, id: &str, on: bool) {
        let mut visible = self.visible_columns.borrow_mut();
        if !on && visible.len() <= 1 {
            return;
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
            if changed && self.plays(tab.id) {
                self.sync_queue(tab);
            }
        }
        self.changed();
    }

    fn current_tab(&self) -> Option<usize> {
        let page = self.notebook.nth_page(self.notebook.current_page())?;
        self.tabs.borrow().iter().position(|t| t.page == page)
    }

    /// The current playlist.
    fn current_id(&self) -> Option<i64> {
        self.current_tab().map(|i| self.tabs.borrow()[i].id)
    }

    /// Is the engine's queue this playlist's? It follows the rows also while nothing plays: a track may be on its way.
    fn plays(&self, playlist: i64) -> bool {
        self.queue_list.get() == Some(playlist)
    }

    fn sync_queue(&self, tab: &Tab) {
        self.player.requeue(tracks_of(&tab.store).collect());
        // The playing track may be in another row now (rows removed above it, a sort).
        if let (Some(_), Some(i)) = (self.playing.get(), self.player.row(self.playing_track.get())) {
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
        let mut rows: Vec<Arc<Track>> = tracks_of(&tab.store).collect();
        let sel = tab.sel.selection();
        let places: Vec<usize> = if only_selection && sel.size() > 1 {
            (0..sel.size() as u32).map(|k| sel.nth(k) as usize).collect()
        } else {
            (0..rows.len()).collect()
        };
        let mut chosen: Vec<Arc<Track>> = places.iter().map(|&i| rows[i].clone()).collect();
        match how {
            Sorting::By(key, descending) => crate::sort::sort(key, descending, &mut chosen),
            Sorting::Randomize => crate::sort::shuffle(&mut chosen),
            Sorting::Reverse => chosen.reverse(),
        }
        for (&i, t) in places.iter().zip(chosen) {
            rows[i] = t;
        }
        let items: Vec<glib::BoxedAnyObject> = rows.iter().cloned().map(glib::BoxedAnyObject::new).collect();
        tab.store.splice(0, n, &items);
        self.order.save(playlist, rows.iter().map(|t| t.id).collect());
        if self.plays(playlist) {
            self.sync_queue(tab);
        }
        self.changed();
    }

    fn play_row(&self, playlist: i64, pos: u32) {
        let tabs = self.tabs.borrow();
        let Some(tab) = tabs.iter().find(|t| t.id == playlist) else { return };
        self.queue_list.set(Some(playlist));
        self.playing.set(Some((playlist, pos)));
        self.player.play(tracks_of(&tab.store).collect(), pos as usize);
    }

    fn play(&self) {
        if self.paused.get() {
            return self.player.send(Cmd::Pause(false));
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
        let Some(id) = self.current_id() else { return };
        self.scans.borrow_mut().push(crate::scan::spawn(paths, id, self.scan_tx.clone(), Some(self.offer_tx.clone())));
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

    /// Add what a playlist file names. Add file(s) and dropping one on the window do the same;
    /// this one shows only playlist files.
    fn pick_m3u(self: &Rc<Self>) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Playlist files (.m3u, .m3u8, .fpl, .xml)"));
        filter.add_suffix("m3u");
        filter.add_suffix("m3u8");
        filter.add_suffix("fpl");
        filter.add_suffix("xml");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let dialog = gtk::FileDialog::builder().title("Open playlist file").modal(true).filters(&filters).build();
        let ui = self.clone();
        dialog.open(Some(&self.win), gio::Cancellable::NONE, move |res| {
            if let Some(p) = res.ok().and_then(|f| f.path()) {
                ui.add_paths(vec![p]);
            }
        });
    }

    /// A new playlist, in a tab behind the others.
    fn add_playlist(self: &Rc<Self>, name: &str) -> anyhow::Result<i64> {
        let id = self.db.borrow().create_playlist(name)?;
        self.add_tab(id, name);
        Ok(id)
    }

    fn new_playlist(self: &Rc<Self>) {
        let name = format!("Playlist {}", self.tabs.borrow().len() + 1);
        if self.add_playlist(&name).is_ok() {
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
        let dialog = window(&self.win, "Rename playlist", 360, -1);
        dialog.set_resizable(false);
        let (row, entry, ok) = name_row(&current);
        margins(&row, 12);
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
        if self.plays(tab.id) {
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
            take_out(&tab.store, &rows);
        } else {
            let _ = self.db.borrow().clear_playlist(tab.id);
            tab.store.remove_all();
        }
        if self.plays(tab.id) {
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
                    gain: Gain::ALL[(self.gain.selected() as usize).min(3)],
                    rev: self.rev.get(),
                    error: &self.error.borrow(),
                    phone: self.phone.borrow().as_ref(),
                }))
            }
            Call::File(id) => Ok(self.db.borrow().path_of(id).map_or(serde_json::Value::Null, serde_json::Value::from)),
            Call::Playlists => Ok(self
                .tabs
                .borrow()
                .iter()
                .map(|t| json!({ "id": t.id, "name": self.notebook.tab_label_text(&t.page).map(|s| s.to_string()).unwrap_or_default() }))
                .collect()),
            Call::Tracks(id) => {
                let tabs = self.tabs.borrow();
                let store = &tabs[self.tab_index(id)?].store;
                Ok(tracks_of(store).map(|t| remote::track_json(&t)).collect())
            }
            Call::Create(name) => {
                let id = self.add_playlist(&name).map_err(|e| e.to_string())?;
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
                self.scans.borrow_mut().push(crate::scan::spawn(paths, id, self.scan_tx.clone(), None));
                ok
            }
            Call::Remove(id, ids) => {
                let i = self.tab_index(id)?;
                let ids: std::collections::HashSet<i64> = ids.into_iter().collect();
                let rows = rows_where(&self.tabs.borrow()[i].store, |t| ids.contains(&t.id));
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
            Call::Pause(want) => { self.player.send(want.map_or(Cmd::TogglePause, Cmd::Pause)); ok }
            Call::Stop => { self.player.send(Cmd::Stop); ok }
            Call::Next => { self.player.send(Cmd::Next); ok }
            Call::Prev => { self.player.send(Cmd::Prev); ok }
            Call::Seek(p) => { self.player.send(Cmd::Seek(self.playing_track.get(), remote::inside(p, self.duration.get()))); ok }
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
            Call::Gain(g) => { self.gain.set_selected(Gain::ALL.iter().position(|x| *x == g).unwrap_or(0) as u32); ok }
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
                let mut hits = remote::Hits::new(&query);
                for tab in self.tabs.borrow().iter().filter(|t| only.is_none_or(|o| o == t.id)) {
                    for row in 0..tab.store.n_items() {
                        if let Some(o) = tab.store.item(row) {
                            hits.check(tab.id, row as usize, &track_of(&o));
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
        // The last batches of one that has finished go into the playlist right after this.
        scans.retain(|s| !s.finished.load(Relaxed));
        let mut parts = Vec::new();
        if !scans.is_empty() {
            if scans.iter().all(|s| s.listed.load(Relaxed)) {
                let total: usize = scans.iter().map(|s| s.total.load(Relaxed)).sum();
                let read: usize = scans.iter().map(|s| s.read.load(Relaxed)).sum();
                let n: usize = scans.iter().map(|s| s.active.load(Relaxed)).sum();
                let rate: f64 = scans.iter().map(|s| f64::from_bits(s.rate.load(Relaxed))).sum();
                parts.push(format!("Adding: {} of {total} files left · {}", total.saturating_sub(read), pace(n, rate)));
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
        // Not all at once when there are thousands: the window has to stay responsive.
        let until = std::time::Instant::now() + Duration::from_millis(25);
        while std::time::Instant::now() < until {
            let Ok((playlist, mut tracks)) = self.scan_rx.try_recv() else { break };
            self.changed();
            let tabs = self.tabs.borrow();
            let Some(tab) = tabs.iter().find(|t| t.id == playlist) else { continue };
            if !self.db.borrow_mut().add_or_report(playlist, &mut tracks) {
                continue;
            }
            let arcs: Vec<Arc<Track>> = tracks.into_iter().map(Arc::new).collect();
            if self.plays(playlist) {
                self.player.add(arcs.clone());
            }
            let items: Vec<glib::BoxedAnyObject> = arcs.into_iter().map(glib::BoxedAnyObject::new).collect();
            tab.store.extend_from_slice(&items);
        }
        while let Ok(offer) = self.offer_rx.try_recv() {
            versions::ask(self, offer);
        }
        let mut last_pos = None;
        while let Ok(ev) = self.player.events.try_recv() {
            match ev {
                Event::TrackStarted(t, info) => {
                    let playlist = self.queue_list.get().unwrap_or(0);
                    // No row when it was taken out meanwhile.
                    self.playing.set(Some((playlist, self.player.row(t.id).map_or(u32::MAX, |i| i as u32))));
                    self.playing_track.set(t.id);
                    self.duration.set(t.duration);
                    self.seek.set_range(0.0, t.duration.max(1.0));
                    self.win.set_title(Some(&format!("{} - {} - barfoo", t.artist, t.display_title())));
                    *self.now.borrow_mut() = Some(t);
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
                Event::Channels(list) => self.channels.show(list),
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

/// The visible column headings with their left edge and width, in view order, and the header's
/// height.
fn header_titles(view: &gtk::ColumnView) -> Option<(Vec<(gtk::Widget, f64, f64)>, f64)> {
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

/// Commands hidden and disabled in read-only mode: those that change existing files, and copying.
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
        ("Look up tags (MusicBrainz, Discogs or XML)…", "app.mb-lookup"),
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

/// `only`: there is certainly no other barfoo window, whose playlists these would be too.
fn build(app: &gtk::Application, only: bool) -> Rc<Ui> {
    gtk::Window::set_default_icon_name(APP_ID);
    let db = Db::open().expect("open playlist database");
    if only {
        db.window_opens();
    }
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
    // One volume per channel of the track playing, for the local outputs.
    let player = Player::new(crate::config::device(), crate::config::BUFFER_MS);
    let channels = channels::Channels::new(player.sender(), &db.setting(channels::SETTING).unwrap_or_default());
    toolbar.append(&channels.button);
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
            reaches the track menu (cell padding would leave gaps). */
         columnview listview row cell { padding: 0; }
         columnview listview row cell > label { padding: 3px 10px; }
         columnview header button { padding-left: 10px; padding-right: 10px; }
         /* Playlist and Settings tabs drawn as folder tabs: rounded top corners, a little apart. */
         notebook.folders > header { padding-top: 4px; }
         /* Column drag: where it will land, and the heading being dragged. */
         columnview header button.drop-left { box-shadow: inset 3px 0 0 0 #3daee9; }
         columnview header button.drop-right { box-shadow: inset -3px 0 0 0 #3daee9; }
         columnview header button.dragging { opacity: 0.45; }
         /* The same for rows of a list (ISO Track Loading). */
         list > row.drop-above { box-shadow: inset 0 3px 0 0 #3daee9; }
         list > row.drop-below { box-shadow: inset 0 -3px 0 0 #3daee9; }
         list > row.dragging > box { opacity: 0.45; }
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
    mode.set_tooltip_text(Some("Read only hides every command that changes existing files (tags, ReplayGain, moving, renaming, deleting). Converting still works."));
    mode_box.append(&mode);
    notebook.set_action_widget(&mode_box, gtk::PackType::Start);
    // Breathing room between the playback bar and the tabs.
    notebook.set_margin_top(8);
    notebook.set_vexpand(true);

    let status = label("Stopped");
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
    win.set_child(Some(&root));

    let (scan_tx, scan_rx) = channel();
    let (offer_tx, offer_rx) = channel();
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
        jobs: RefCell::default(),
        closing: Cell::new(Closing::No),
        scans: RefCell::new(Vec::new()),
        seek: seek.clone(),
        tabs: RefCell::new(Vec::new()),
        db: RefCell::new(db),
        playlists_ready: Cell::new(false),
        order: crate::db::OrderSaver::new(),
        player,
        scan_tx,
        scan_rx,
        offer_tx,
        offer_rx,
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
        channels: channels.clone(),
        volume: volume.clone(),
        mute: mute.clone(),
        volume_sync: Cell::new(false),
        amp_volume: Cell::new(None),
        volume_touched: Cell::new(None),
        shuffle: shuffle.clone(),
        calls: remote::start(),
        rev: Cell::new(remote::first_rev()),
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

    // Right-clicks nothing else took (the empty part of the tab bar, say) get the playlist
    // menu too; rows, tabs and list space claim theirs first. The toolbar and status bar give
    // the same menu.
    for w in [ui.notebook.upcast_ref::<gtk::Widget>(), toolbar.upcast_ref(), status_row.upcast_ref()] {
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        let weak = Rc::downgrade(&ui);
        click.connect_pressed(move |g, _, x, y| {
            let (Some(ui), Some(w)) = (weak.upgrade(), g.widget()) else { return };
            let Some(id) = ui.current_id() else { return };
            g.set_state(gtk::EventSequenceState::Claimed);
            ui.playlist_menu(id, &w, x, y);
        });
        w.add_controller(click);
    }
    let mut lists = ui.db.borrow().playlists().unwrap_or_default();
    if lists.is_empty() {
        if let Ok(id) = ui.db.borrow().create_playlist("Default") {
            lists.push((id, "Default".into()));
        }
    }
    for (id, name) in lists {
        ui.add_tab(id, &name);
    }

    let action = |name: &str, accel: &[&str], f: Box<dyn Fn(&Rc<Ui>)>| {
        let a = gio::SimpleAction::new(name, None);
        let ui = ui.clone();
        a.connect_activate(move |_, _| f(&ui));
        app.add_action(&a);
        // macOS has the Command key for these.
        #[cfg(target_os = "macos")]
        let accel: Vec<String> = accel.iter().map(|a| a.replace("<Ctrl>", "<Meta>")).collect();
        #[cfg(target_os = "macos")]
        let accel: &[&str] = &accel.iter().map(String::as_str).collect::<Vec<_>>();
        app.set_accels_for_action(&format!("app.{name}"), accel);
    };
    action("add-files", &["<Ctrl>o"], Box::new(|ui| ui.pick(false)));
    action("open-m3u", &[], Box::new(|ui| ui.pick_m3u()));
    action("search", &["<Ctrl>f"], Box::new(|ui| search::open(ui)));
    action("refresh-playlist", &["F5"], Box::new(|ui| ui.refresh_playlist()));
    {
        // Its tick is set when the menu opens (`playlist_menu`).
        let a = gio::SimpleAction::new_stateful("clear-on-close", None, &false.to_variant());
        let u = ui.clone();
        a.connect_activate(move |a, _| {
            let Some(id) = u.current_id() else { return };
            let on = !u.db.borrow().clears_on_close(id);
            let saved = u.db.borrow().set_clears_on_close(id, on);
            match saved {
                Ok(()) => a.set_state(&on.to_variant()),
                Err(e) => eprintln!("barfoo: not saved: {e:#}"),
            }
        });
        app.add_action(&a);
    }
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
                if let Some(id) = ui.current_id() {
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
    action("optimize-mp4", &[], Box::new(|ui| actions::optimize_mp4(ui)));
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
        ui.player.send(Cmd::ChannelGain(ui.channels.initial()));
        {
            // Kept for next time once the panel is closed.
            let u = ui.clone();
            if let Some(p) = ui.channels.button.popover() {
                p.connect_closed(move |_| u.db.borrow().set_setting(channels::SETTING, &u.channels.saved()));
            }
        }
        ui.offer_controls(ui.choice().out);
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
    ui.apply_mode();
    let loader = ui.load_playlists(app, root);
    {
        let u = ui.clone();
        win.connect_close_request(move |w| {
            if !u.may_close() {
                return glib::Propagation::Stop;
            }
            // Silence first, then tidy up.
            u.player.quit();
            if u.playlists_ready.get() {
                u.save_view();
            } else if let Some(source) = glib::MainContext::default().find_source_by_id(&loader) {
                // Release the reader before housekeeping checkpoints the database.
                source.destroy();
            }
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
            u.order.finish();
            match db.housekeeping() {
                Ok(done) => eprintln!("barfoo: database: {done}"),
                Err(e) => eprintln!("barfoo: database housekeeping: {e:#}"),
            }
            if only {
                db.window_closes();
            }
            glib::Propagation::Proceed
        });
        // Also every few seconds, so a run stopped from the terminal keeps its place.
        let u = ui.clone();
        glib::timeout_add_seconds_local(5, move || {
            if u.playlists_ready.get() {
                u.save_view();
            }
            glib::ControlFlow::Continue
        });
    }

    let u = ui.clone();
    seek.connect_change_value(move |_, _, v| {
        // Where the length isn't known the bar says nothing of where to go.
        if u.playing.get().is_some() && u.duration.get() > 0.0 {
            u.player.send(Cmd::Seek(u.playing_track.get(), v.clamp(0.0, u.duration.get())));
        }
        glib::Propagation::Proceed
    });

    let u = ui.clone();
    glib::timeout_add_local(Duration::from_millis(50), move || {
        // Remote calls and incoming scans must see complete playlists.
        if u.playlists_ready.get() {
            u.tick();
        }
        glib::ControlFlow::Continue
    });

    win.present();
    ui
}

const APP_ID: &str = "org.barfoo.Player";
#[cfg(not(any(windows, target_os = "macos")))]
const ICON: &str = include_str!("../assets/barfoo.svg");

/// barfoo.exe itself has no console (`console`), but a copy of it marked as a command-line program gets
/// one of its own from Explorer: close that. One shared with a shell is left alone.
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
#[cfg(not(any(windows, target_os = "macos")))]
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

/// Where GTK finds its settings, barfoo's icons and what reads BMP pictures, when barfoo runs from its app.
#[cfg(target_os = "macos")]
fn within_bundle() {
    let share = std::env::current_exe().and_then(|e| e.canonicalize()).ok().and_then(|e| Some(e.parent()?.parent()?.join("Resources/share")));
    let Some(share) = share.filter(|s| s.is_dir()) else { return };
    // SAFETY: no other thread of barfoo's runs yet.
    unsafe {
        std::env::set_var("XDG_DATA_DIRS", &share);
        std::env::set_var("GSETTINGS_SCHEMA_DIR", share.join("glib-2.0/schemas"));
        std::env::set_var("GDK_PIXBUF_MODULE_FILE", share.join("loaders.cache"));
    }
}

/// Start the window with these files and folders added ("Open with"). When barfoo is running already,
/// they go to that one, and its window comes forward.
pub fn run(files: &[PathBuf]) {
    #[cfg(target_os = "macos")]
    within_bundle();
    // Drawn with OpenGL, GTK's choice here, the window stayed black on Macs without a graphics card of their own (virtual ones).
    #[cfg(target_os = "macos")]
    if std::env::var_os("GSK_RENDERER").is_none() {
        // SAFETY: no other thread of barfoo's runs yet.
        unsafe { std::env::set_var("GSK_RENDERER", "cairo") };
    }
    #[cfg(windows)]
    leave_console();
    // GTK would start a D-Bus of its own (gdbus.exe), and wait two seconds for it where it doesn't come up. barfoo has no use for
    // one here: `handover` sees to a single window.
    #[cfg(windows)]
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        // SAFETY: no other thread of barfoo's runs yet.
        unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", "disabled:") };
    }
    #[cfg(windows)]
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(windows::Win32::UI::WindowsAndMessaging::ASFW_ANY) };
    #[cfg(any(windows, target_os = "macos"))]
    let (first, flags) = {
        match handover::begin(&crate::config::data_dir(), files, Duration::from_secs(30)) {
            Ok(Some(first)) => (Some(first), gio::ApplicationFlags::NON_UNIQUE),
            Ok(None) => return,
            Err(e) => {
                eprintln!("barfoo: can't tell whether barfoo is open already: {e}");
                (None, gio::ApplicationFlags::NON_UNIQUE)
            }
        }
    };
    #[cfg(any(windows, target_os = "macos"))]
    let only = first.is_some();
    // Elsewhere GTK sees to it that there is one.
    #[cfg(not(any(windows, target_os = "macos")))]
    let (only, flags) = (true, gio::ApplicationFlags::empty());
    #[cfg(not(any(windows, target_os = "macos")))]
    install_desktop_entry();
    let app = gtk::Application::builder().application_id(APP_ID).flags(flags | gio::ApplicationFlags::HANDLES_OPEN).build();
    // Launching barfoo again activates the running copy: bring its window forward rather than
    // building a second one (which also tried to open the remote-control port twice).
    let shown: Rc<RefCell<std::rc::Weak<Ui>>> = Rc::default();
    let show = {
        let shown = shown.clone();
        move |app: &gtk::Application| -> Rc<Ui> {
            let running = shown.borrow().upgrade().filter(|_| !app.windows().is_empty());
            match running {
                Some(ui) => {
                    ui.win.present();
                    ui
                }
                None => {
                    let ui = build(app, only);
                    shown.replace(Rc::downgrade(&ui));
                    ui
                }
            }
        }
    };
    let s = show.clone();
    app.connect_activate(move |app| {
        s(app);
    });
    app.connect_open(move |app, files, _| {
        show(app).add_paths(files.iter().filter_map(|f| f.path()).collect());
    });
    // Windows and macOS: with the files of the others that are being opened just now.
    #[cfg(any(windows, target_os = "macos"))]
    let files: &[PathBuf] = {
        let mut arriving = handover::Arriving::new(files);
        let shown = shown.clone();
        glib::timeout_add_local(Duration::from_millis(100), move || {
            // Closing: left for the next barfoo.
            let Some(ui) = shown.borrow().upgrade().filter(|ui| ui.win.is_visible()) else { return glib::ControlFlow::Continue };
            if let Some(files) = first.as_ref().and_then(|f| f.take()) {
                ui.win.present();
                arriving.add(files);
            }
            if let Some(files) = arriving.ready() {
                ui.add_paths(files);
            }
            glib::ControlFlow::Continue
        });
        &[]
    };
    let args: Vec<String> = std::iter::once("barfoo".to_string()).chain(files.iter().map(|f| f.to_string_lossy().into_owned())).collect();
    app.run_with_args(&args);
}
