//! Configuration > Settings: the machine-specific settings (library folders, HDMI device, DLNA
//! renderer), saved to the settings file by `config::save`.

use super::Ui;
use crate::config::{self, Settings};
use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{channel, TryRecvError};
use std::time::Duration;

fn heading(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.add_css_class("heading");
    l.set_xalign(0.0);
    l.set_margin_top(6);
    l
}

fn note(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.add_css_class("dim-label");
    l.set_wrap(true);
    l.set_xalign(0.0);
    l
}

/// "Set by VAR: ..." when an environment variable overrides the setting.
fn override_note(env: &str) -> Option<gtk::Label> {
    config::overridden(env).map(|v| {
        let l = note(&format!("{env} is set ({v}): it is used instead of this setting while it is set."));
        l.remove_css_class("dim-label");
        l.add_css_class("warning");
        l
    })
}

/// The library folder list: rows of folder + Remove, kept in step with `folders`.
struct Folders {
    folders: RefCell<Vec<String>>,
    list: gtk::ListBox,
}

impl Folders {
    fn refill(self: &Rc<Self>) {
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row);
        }
        let folders = self.folders.borrow().clone();
        if folders.is_empty() {
            let l = note(&format!("No folders chosen: your Music folder ({}) is used.", config::music_dir().display()));
            l.set_margin_top(6);
            l.set_margin_bottom(6);
            l.set_margin_start(8);
            self.list.append(&l);
            return;
        }
        for (i, f) in folders.iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.set_margin_top(3);
            row.set_margin_bottom(3);
            row.set_margin_start(8);
            row.set_margin_end(4);
            let label = gtk::Label::new(Some(f));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            if !config::expand(f).is_dir() {
                label.set_tooltip_text(Some("This folder can't be found right now."));
                label.add_css_class("dim-label");
            }
            row.append(&label);
            let remove = gtk::Button::from_icon_name("list-remove-symbolic");
            remove.set_tooltip_text(Some("Remove this folder"));
            remove.add_css_class("flat");
            let me = self.clone();
            remove.connect_clicked(move |_| {
                me.folders.borrow_mut().remove(i);
                me.refill();
            });
            row.append(&remove);
            self.list.append(&row);
        }
    }

    fn add(self: &Rc<Self>, parent: &gtk::Window) {
        let d = gtk::FileDialog::builder().title("Add library folder(s)").modal(true).build();
        let me = self.clone();
        d.select_multiple_folders(Some(parent), gio::Cancellable::NONE, move |r| {
            let Ok(files) = r else { return };
            for f in files.iter::<gio::File>().flatten() {
                if let Some(p) = f.path() {
                    let p = p.to_string_lossy().into_owned();
                    if !me.folders.borrow().contains(&p) {
                        me.folders.borrow_mut().push(p);
                    }
                }
            }
            me.refill();
        });
    }
}

pub fn open(ui: &Rc<Ui>) {
    let current = config::settings();
    let win = gtk::Window::builder().title("Settings").transient_for(&ui.win).modal(true).default_width(640).default_height(600).build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
        m(&root, 14);
    }

    // Library folders.
    root.append(&heading("Library folders"));
    root.append(&note("The folders the remote app can browse and add music from."));
    if let Some(n) = override_note("BARFOO_LIBRARY") {
        root.append(&n);
    }
    let folders = Rc::new(Folders { folders: RefCell::new(current.library.clone()), list: gtk::ListBox::new() });
    folders.list.set_selection_mode(gtk::SelectionMode::None);
    folders.list.add_css_class("boxed-list");
    folders.refill();
    let scroll = gtk::ScrolledWindow::builder().child(&folders.list).min_content_height(120).vexpand(true).build();
    scroll.set_has_frame(true);
    root.append(&scroll);
    let add = gtk::Button::with_label("Add folder(s)…");
    add.set_halign(gtk::Align::Start);
    {
        let (f, w) = (folders.clone(), win.clone());
        add.connect_clicked(move |_| f.add(&w));
    }
    root.append(&add);

    // HDMI output device.
    root.append(&heading("HDMI output device"));
    root.append(&note("The ALSA device barfoo plays to when the output is HDMI."));
    if let Some(n) = override_note("BARFOO_DEVICE") {
        root.append(&n);
    }
    let ports = crate::output::hdmi_ports();
    let mut labels = vec!["Automatic: the connected HDMI output with the most channels".to_string()];
    for p in &ports {
        labels.push(match (p.connected, p.monitor.is_empty()) {
            (true, false) => format!("{}: {} ({} channels)", p.device, p.monitor, p.channels),
            (true, true) => format!("{}: connected ({} channels)", p.device, p.channels),
            (false, _) => format!("{}: nothing connected", p.device),
        });
    }
    labels.push("Other ALSA device…".to_string());
    let other_index = labels.len() as u32 - 1;
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let device = gtk::DropDown::from_strings(&label_refs);
    let custom = gtk::Entry::builder().placeholder_text("ALSA device, for example hw:0,3 or hdmi:CARD=PCH,DEV=1").build();
    let selected = match current.device.as_str() {
        "" => 0,
        d => match ports.iter().position(|p| p.device == d) {
            Some(i) => i as u32 + 1,
            None => {
                custom.set_text(d);
                other_index
            }
        },
    };
    device.set_selected(selected);
    custom.set_visible(selected == other_index);
    {
        let c = custom.clone();
        device.connect_selected_notify(move |d| c.set_visible(d.selected() == other_index));
    }
    root.append(&device);
    root.append(&custom);

    // DLNA renderer.
    root.append(&heading("DLNA renderer"));
    root.append(&note("The network amplifier or streamer barfoo plays to when the output is DLNA, matched by name. Leave it empty to use the first one found."));
    if let Some(n) = override_note("BARFOO_RENDERER") {
        root.append(&n);
    }
    let renderer_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let renderer = gtk::Entry::builder().text(&current.dlna_renderer).placeholder_text("First renderer found").hexpand(true).build();
    let search = gtk::Button::with_label("Search network");
    renderer_row.append(&renderer);
    renderer_row.append(&search);
    root.append(&renderer_row);
    let found = gtk::ListBox::new();
    found.add_css_class("boxed-list");
    found.set_visible(false);
    root.append(&found);
    let status = note("");
    status.set_visible(false);
    root.append(&status);
    {
        let (renderer, found) = (renderer.clone(), found.clone());
        found.connect_row_activated(move |_, row| {
            if let Some(name) = row.child().and_downcast::<gtk::Label>() {
                renderer.set_text(&name.text());
            }
        });
    }
    {
        let (found, status) = (found.clone(), status.clone());
        search.connect_clicked(move |b| {
            b.set_sensitive(false);
            found.set_visible(false);
            status.set_text("Searching the network…");
            status.set_visible(true);
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                let _ = tx.send(crate::dlna::names().map_err(|e| format!("{e:#}")));
            });
            let (b, found, status) = (b.clone(), found.clone(), status.clone());
            glib::timeout_add_local(Duration::from_millis(100), move || {
                let result = match rx.try_recv() {
                    Ok(r) => r,
                    Err(TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(TryRecvError::Disconnected) => Err("the search stopped".to_string()),
                };
                b.set_sensitive(true);
                while let Some(row) = found.first_child() {
                    found.remove(&row);
                }
                match result {
                    Ok(names) if !names.is_empty() => {
                        for n in &names {
                            let l = gtk::Label::new(Some(n));
                            l.set_xalign(0.0);
                            l.set_margin_top(6);
                            l.set_margin_bottom(6);
                            l.set_margin_start(8);
                            found.append(&l);
                        }
                        found.set_visible(true);
                        status.set_text("Click a renderer to use it.");
                    }
                    Ok(_) => status.set_text("No DLNA renderer answered. Check that it is switched on and on this network."),
                    Err(e) => status.set_text(&format!("Search failed: {e}")),
                }
                glib::ControlFlow::Break
            });
        });
    }

    root.append(&note("A new device or renderer is used the next time barfoo starts. Library folders change at once."));

    let bbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bbox.set_halign(gtk::Align::End);
    bbox.set_margin_top(6);
    let cancel = gtk::Button::with_label("Cancel");
    let save = gtk::Button::with_label("Save");
    save.add_css_class("suggested-action");
    bbox.append(&cancel);
    bbox.append(&save);
    root.append(&bbox);
    win.set_child(Some(&root));
    {
        let w = win.clone();
        cancel.connect_clicked(move |_| w.close());
    }
    {
        let w = win.clone();
        save.connect_clicked(move |_| {
            let dev = match device.selected() {
                0 => String::new(),
                i if i == other_index => custom.text().trim().to_string(),
                i => ports[i as usize - 1].device.clone(),
            };
            let s = Settings { library: folders.folders.borrow().clone(), device: dev, dlna_renderer: renderer.text().trim().to_string() };
            match config::save(&s) {
                Ok(()) => w.close(),
                Err(e) => {
                    gtk::AlertDialog::builder().message(format!("Could not save the settings to {}: {e}", config::path().display())).modal(true).build().show(Some(&w));
                }
            }
        });
    }
    win.present();
}
