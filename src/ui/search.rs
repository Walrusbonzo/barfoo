//! Search (Ctrl+F), after foobar2000's: type and matching tracks are listed at once; open one
//! to jump to it and play it, or select every match in its playlist, or copy them all to a
//! new playlist.
//!
//! Each word must appear somewhere in the track (artist, title, album, year, codec or file
//! path), ignoring case. `field:value` limits a word to one field (artist, title, album,
//! year, codec, path); a leading '-' excludes a word.

use super::{track_of, Ui};
use crate::track::{fmt_time, matches, Track};
use gtk::prelude::*;
use gtk::glib;
use gtk4 as gtk;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// Results shown at most; the count still covers all matches.
const SHOWN: usize = 2000;

struct Hit {
    playlist: i64,
    row: u32,
    track: Arc<Track>,
}

/// Where these hits of one playlist are now: rows move when the playlist is sorted or changed
/// after the search, and a track taken out of it has none.
fn rows_now<'a>(ui: &Ui, playlist: i64, hits: impl Iterator<Item = &'a Hit>) -> Vec<u32> {
    let tabs = ui.tabs.borrow();
    let Some(store) = tabs.iter().find(|t| t.id == playlist).map(|t| &t.store) else { return Vec::new() };
    let id_at = |r: u32| store.item(r).map(|o| track_of(&o).id);
    let mut index: Option<std::collections::HashMap<i64, u32>> = None;
    hits.filter_map(|h| {
        if id_at(h.row) == Some(h.track.id) {
            return Some(h.row);
        }
        let index = index.get_or_insert_with(|| (0..store.n_items()).filter_map(|r| Some((id_at(r)?, r))).collect());
        index.get(&h.track.id).copied()
    })
    .collect()
}

pub fn open(ui: &Rc<Ui>) {
    let win = gtk::Window::builder().title("Search").transient_for(&ui.win).default_width(760).default_height(520).build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
        m(&root, 12);
    }
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let entry = gtk::SearchEntry::builder().hexpand(true).placeholder_text("Artist, title, album, year… (artist:name, -exclude)").build();
    let scope = gtk::DropDown::from_strings(&["Current playlist", "All playlists"]);
    scope.set_selected(ui.db.borrow().setting("search.scope").and_then(|v| v.parse().ok()).unwrap_or(0u32).min(1));
    bar.append(&entry);
    bar.append(&scope);
    root.append(&bar);
    // Only the rows on screen have a widget, so refilling the list costs little.
    let lines = gtk::StringList::new(&[]);
    let picked = gtk::SingleSelection::new(Some(lines.clone()));
    let rows = gtk::SignalListItemFactory::new();
    rows.connect_setup(|_, item| {
        let l = gtk::Label::new(None);
        l.set_xalign(0.0);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        l.set_margin_top(3);
        l.set_margin_bottom(3);
        l.set_margin_start(6);
        if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
            item.set_child(Some(&l));
        }
    });
    rows.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
        if let (Some(l), Some(s)) = (item.child().and_downcast::<gtk::Label>(), item.item().and_downcast::<gtk::StringObject>()) {
            l.set_text(&s.string());
        }
    });
    let list = gtk::ListView::new(Some(picked.clone()), Some(rows));
    root.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).min_content_height(120).build());
    let status = gtk::Label::new(Some("Type to search."));
    status.set_xalign(0.0);
    status.add_css_class("dim-label");
    root.append(&status);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let select = gtk::Button::with_label("Select in playlist");
    select.set_tooltip_text(Some("Select every match in its playlist, ready for the right-click menu"));
    let send = gtk::Button::with_label("Send to new playlist");
    let play = gtk::Button::with_label("Play");
    play.add_css_class("suggested-action");
    for b in [&select, &send, &play] {
        b.set_sensitive(false);
        buttons.append(b);
    }
    root.append(&buttons);
    win.set_child(Some(&root));

    let hits: Rc<RefCell<Vec<Hit>>> = Rc::default();
    let refresh = {
        let (ui, entry, scope, list, lines, status, hits, buttons) =
            (ui.clone(), entry.clone(), scope.clone(), list.clone(), lines.clone(), status.clone(), hits.clone(), [select.clone(), send.clone(), play.clone()]);
        Rc::new(move || {
            let mut shown: Vec<String> = Vec::new();
            let query = entry.text().trim().to_string();
            let mut found = Vec::new();
            if !query.is_empty() {
                let current = ui.current_tab();
                let tabs = ui.tabs.borrow();
                let names: Vec<String> = tabs.iter().map(|t| ui.notebook.tab_label_text(&t.page).map(|s| s.to_string()).unwrap_or_default()).collect();
                for (ti, tab) in tabs.iter().enumerate() {
                    if scope.selected() == 0 && Some(ti) != current {
                        continue;
                    }
                    for row in 0..tab.store.n_items() {
                        let Some(obj) = tab.store.item(row) else { continue };
                        let t = track_of(&obj);
                        if matches(&t, &query) {
                            if found.len() < SHOWN {
                                let mut line = format!("{} — {}", if t.artist.is_empty() { "?" } else { &t.artist }, t.display_title());
                                if !t.album.is_empty() {
                                    line.push_str(&format!("  ·  {}", t.album));
                                }
                                if !t.year.is_empty() {
                                    line.push_str(&format!(" ({})", t.year.chars().take(4).collect::<String>()));
                                }
                                line.push_str(&format!("  ·  {}", fmt_time(t.duration)));
                                if scope.selected() == 1 {
                                    line.push_str(&format!("  ·  [{}]", names[ti]));
                                }
                                shown.push(line);
                            }
                            found.push(Hit { playlist: tab.id, row, track: t });
                        }
                    }
                }
            }
            status.set_text(&match (query.is_empty(), found.len()) {
                (true, _) => "Type to search.".to_string(),
                (_, 0) => "No matches.".to_string(),
                (_, n) if n > SHOWN => format!("{n} matches (first {SHOWN} shown)"),
                (_, 1) => "1 match".to_string(),
                (_, n) => format!("{n} matches"),
            });
            for b in &buttons {
                b.set_sensitive(!found.is_empty());
            }
            *hits.borrow_mut() = found;
            lines.splice(0, lines.n_items(), &shown.iter().map(String::as_str).collect::<Vec<_>>());
            if !shown.is_empty() {
                list.scroll_to(0, gtk::ListScrollFlags::SELECT, None);
            }
        })
    };
    {
        let r = refresh.clone();
        entry.connect_search_changed(move |_| r());
    }
    {
        let (r, ui) = (refresh.clone(), ui.clone());
        scope.connect_selected_notify(move |d| {
            ui.db.borrow().set_setting("search.scope", &d.selected().to_string());
            r();
        });
    }
    // Open a result: jump to it in its playlist and play it.
    let play_hit = {
        let (ui, hits) = (ui.clone(), hits.clone());
        Rc::new(move |i: usize| {
            let target = hits.borrow().get(i).and_then(|h| Some((h.playlist, *rows_now(&ui, h.playlist, std::iter::once(h)).first()?)));
            if let Some((playlist, row)) = target {
                ui.reveal(playlist, &[row]);
                ui.play_row(playlist, row);
            }
        })
    };
    {
        let p = play_hit.clone();
        list.connect_activate(move |_, row| p(row as usize));
    }
    {
        let (p, picked) = (play_hit.clone(), picked.clone());
        // Enter in the search box plays the highlighted result.
        entry.connect_activate(move |_| {
            if picked.selected_item().is_some() {
                p(picked.selected() as usize);
            }
        });
    }
    {
        let (p, picked) = (play_hit, picked.clone());
        play.connect_clicked(move |_| {
            if picked.selected_item().is_some() {
                p(picked.selected() as usize);
            }
        });
    }
    {
        // Every match in the playlist of the highlighted (or first) result.
        let (ui, hits) = (ui.clone(), hits.clone());
        select.connect_clicked(move |_| {
            let hits = hits.borrow();
            // Past the end when no row is highlighted.
            let at = picked.selected() as usize;
            let Some(playlist) = hits.get(at).or(hits.first()).map(|h| h.playlist) else { return };
            let rows = rows_now(&ui, playlist, hits.iter().filter(|h| h.playlist == playlist));
            ui.reveal(playlist, &rows);
            ui.win.present();
        });
    }
    {
        let (ui, hits, entry) = (ui.clone(), hits.clone(), entry.clone());
        send.connect_clicked(move |_| {
            let tracks: Vec<Track> = hits.borrow().iter().map(|h| Track { id: 0, ..(*h.track).clone() }).collect();
            if tracks.is_empty() {
                return;
            }
            let name = format!("Search: {}", entry.text().trim());
            if let Ok(id) = ui.db.borrow().create_playlist(&name) {
                ui.add_tab(id, &name, Vec::new());
                let _ = ui.scan_tx.send((id, tracks));
            }
            if let Some(page) = ui.tabs.borrow().last().map(|t| t.page.clone()) {
                ui.notebook.set_current_page(ui.notebook.page_num(&page));
            }
        });
    }
    {
        // Escape closes the window, as in foobar2000.
        let keys = gtk::EventControllerKey::new();
        let w = win.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                w.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        win.add_controller(keys);
    }
    win.present();
    entry.grab_focus();
}
