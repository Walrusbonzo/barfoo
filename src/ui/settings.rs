//! The Settings window (right-click > Settings), in tabs: library folders, outputs and DSD, which
//! `config::save` keeps in the settings file, ISO Track Loading (`isoload`) and the decode
//! problem log (`problems`).

use super::Ui;
use crate::config::{self, Settings};
use crate::convert::RATES;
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

/// A warning that an environment variable overrides the setting, when one does.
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

/// The DLNA devices found: rows of device + Test formats + Remove. Kept in the settings file,
/// which each change goes to at once.
struct Devices {
    ui: Rc<Ui>,
    win: gtk::Window,
    list: gtk::ListBox,
}

impl Devices {
    fn refill(self: &Rc<Self>) {
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row);
        }
        let devices = config::settings().dlna_devices;
        self.list.set_visible(!devices.is_empty());
        for d in devices {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.set_margin_top(3);
            row.set_margin_bottom(3);
            row.set_margin_start(8);
            row.set_margin_end(4);
            let shown = d.label();
            let label = gtk::Label::new(Some(&shown));
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            row.append(&label);
            // The device's own name beside the user's, to tell which one it is.
            let own = note(if shown == d.name { "" } else { &d.name });
            own.set_wrap(false);
            own.set_hexpand(true);
            own.set_ellipsize(gtk::pango::EllipsizeMode::End);
            row.append(&own);
            let rename = gtk::Button::with_label("Rename…");
            rename.set_tooltip_text(Some("Choose what barfoo calls this device"));
            let (me, device) = (self.clone(), d.clone());
            rename.connect_clicked(move |_| me.rename(&device));
            row.append(&rename);
            let test = gtk::Button::with_label("Test formats…");
            test.set_tooltip_text(Some("Find out which of your music's formats this device plays as they are"));
            let (me, device) = (self.clone(), d.clone());
            test.connect_clicked(move |_| super::profiler::open(&me.win, device.clone()));
            row.append(&test);
            let remove = gtk::Button::from_icon_name("list-remove-symbolic");
            remove.set_tooltip_text(Some("Remove this device from the outputs"));
            remove.add_css_class("flat");
            let me = self.clone();
            remove.connect_clicked(move |_| {
                let mut s = config::settings();
                s.dlna_devices.retain(|x| x.id != d.id);
                s.dlna_names.retain(|(id, _)| *id != d.id);
                if s.dlna_renderer == d.name {
                    s.dlna_renderer.clear();
                }
                me.save(s);
            });
            row.append(&remove);
            self.list.append(&row);
        }
    }

    /// Ask for a name to show instead of the device's own, which stays as it is.
    fn rename(self: &Rc<Self>, d: &crate::dlna::Device) {
        let dialog = gtk::Window::builder().title("Rename device").transient_for(&self.win).modal(true).resizable(false).default_width(400).build();
        let root = page(10);
        let entry = gtk::Entry::builder().text(d.label()).placeholder_text(&d.name).activates_default(true).hexpand(true).build();
        let ok = gtk::Button::with_label("Rename");
        ok.add_css_class("suggested-action");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&entry);
        row.append(&ok);
        root.append(&row);
        root.append(&note(&format!("Only barfoo uses this name. Leave it empty to go back to the device's own: {}", d.name)));
        dialog.set_child(Some(&root));
        dialog.set_default_widget(Some(&ok));
        let (me, w, e, d) = (self.clone(), dialog.clone(), entry.clone(), d.clone());
        ok.connect_clicked(move |_| {
            let name = e.text().trim().to_string();
            let mut s = config::settings();
            s.dlna_names.retain(|(id, _)| *id != d.id);
            if !name.is_empty() && name != d.name {
                s.dlna_names.push((d.id.clone(), name));
            }
            w.close();
            me.save(s);
        });
        dialog.present();
        entry.grab_focus();
    }

    /// Add what a search found. Devices found before stay: one may only be switched off.
    fn add(self: &Rc<Self>, found: Vec<crate::dlna::Renderer>) -> String {
        let mut s = config::settings();
        let new = crate::dlna::merge(&mut s, found);
        match (self.save(s), new) {
            (false, _) => String::new(),
            (_, 0) => "No new devices.".to_string(),
            (_, 1) => "1 new device, now in the list of outputs.".to_string(),
            (_, n) => format!("{n} new devices, now in the list of outputs."),
        }
    }

    fn save(self: &Rc<Self>, s: Settings) -> bool {
        let saved = config::save(&s);
        if let Err(e) = &saved {
            gtk::AlertDialog::builder().message(format!("Could not save the settings to {}: {e}", config::path().display())).modal(true).build().show(Some(&self.win));
        }
        self.refill();
        self.ui.refresh_outputs();
        saved.is_ok()
    }
}

/// A tab's content: a column with a margin around it.
pub(super) fn page(spacing: i32) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, spacing);
    for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
        m(&b, 14);
    }
    b
}

/// Open the window, at the decode problem log if `log`, else at the first tab.
pub fn open(ui: &Rc<Ui>, log: bool) {
    let current = config::settings();
    let win = gtk::Window::builder().title("Settings").transient_for(&ui.win).modal(true).default_width(900).default_height(620).build();
    let tabs = gtk::Notebook::new();
    tabs.set_vexpand(true);
    // The look of the playlist tabs (the style is in ui.rs).
    tabs.add_css_class("folders");

    // Library folders.
    let root = page(8);
    tabs.append_page(&root, Some(&gtk::Label::new(Some("Library"))));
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
    root.append(&heading("Remembered files"));
    root.append(&note("barfoo remembers what it read from each file you add, on this PC only, so adding it again is quick. Files that have changed are read again, and Refresh playlist always reads them."));
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let forget = gtk::Button::with_label("Forget them");
    let status = note("");
    status.set_hexpand(true);
    let remembered = |n: usize| match n {
        0 => "Nothing remembered.".to_string(),
        1 => "1 file or disc remembered.".to_string(),
        n => format!("{n} files and discs remembered."),
    };
    let n = crate::filecache::count();
    status.set_text(&remembered(n));
    forget.set_sensitive(n > 0);
    row.append(&forget);
    row.append(&status);
    root.append(&row);
    forget.connect_clicked(move |b| {
        if crate::filecache::clear() {
            status.set_text(&remembered(0));
            b.set_sensitive(false);
        } else {
            status.set_text("They could not be removed just now. Try again in a moment.");
        }
    });

    let iso = super::isoload::Tab::new();
    tabs.append_page(&iso.root, Some(&gtk::Label::new(Some("ISO Track Loading"))));

    // HDMI output device. The tab scrolls: the list of DLNA devices can be long.
    let root = page(8);
    let scroll = gtk::ScrolledWindow::builder().child(&root).hscrollbar_policy(gtk::PolicyType::Never).build();
    tabs.append_page(&scroll, Some(&gtk::Label::new(Some("Outputs"))));
    root.append(&heading(if cfg!(windows) { "Exclusive output device" } else { "HDMI output device" }));
    root.append(&note(if cfg!(windows) {
        "The device barfoo takes over, bypassing the Windows mixer, when the output is Exclusive. A change is used the next time barfoo starts."
    } else {
        "The ALSA device barfoo plays to when the output is HDMI. A change is used the next time barfoo starts."
    }));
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
    labels.push(if cfg!(windows) { "Other device…" } else { "Other ALSA device…" }.to_string());
    let other_index = labels.len() as u32 - 1;
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let device = gtk::DropDown::from_strings(&label_refs);
    let custom = gtk::Entry::builder().placeholder_text(if cfg!(windows) {
        "Device name as Windows shows it, or default"
    } else {
        "ALSA device, for example hw:0,3 or hdmi:CARD=PCH,DEV=1"
    }).build();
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

    // A CD-ROM drive for copy-protected DVD-Audio discs.
    root.append(&heading("CD-ROM drive"));
    root.append(&note("A copy-protected DVD-Audio disc keeps its keys in a part only a CD-ROM drive can read. When the disc itself sits in the drive, its image can play from an ISO file. Empty: the first of /dev/cdrom, /dev/sr0 and /dev/dvd that opens. Linux only; a change is used from the next disc."));
    if let Some(n) = override_note("BARFOO_CDROM") {
        root.append(&n);
    }
    let cdrom = gtk::Entry::builder().placeholder_text("/dev/sr1, for instance").build();
    cdrom.set_text(&current.cdrom);
    cdrom.set_sensitive(!cfg!(windows));
    root.append(&cdrom);

    // Dolby Atmos.
    root.append(&heading("Dolby Atmos"));
    root.append(&note("What Atmos in TrueHD is rendered for, by barfoo's own renderer: on every output, and when converting. Off plays the ordinary 5.1 or 7.1 channels of the same stream, bit for bit. HDMI passthrough leaves Atmos to the receiver either way. A change is used from the next track."));
    if let Some(n) = override_note("BARFOO_ATMOS") {
        root.append(&n);
    }
    let names: Vec<&str> = std::iter::once("Off").chain(crate::atmos::LAYOUTS.iter().map(|l| l.1)).collect();
    let atmos = gtk::DropDown::from_strings(&names);
    atmos.set_selected(crate::atmos::LAYOUTS.iter().position(|l| l.0 == current.atmos).map_or(0, |i| i as u32 + 1));
    root.append(&atmos);

    // DLNA devices.
    root.append(&heading("DLNA devices"));
    root.append(&note("Network amplifiers, streamers and TVs. Search to find them: each one is then offered in the list of outputs. This takes effect at once."));
    if let Some(n) = override_note("BARFOO_RENDERER") {
        root.append(&n);
    }
    let devices = Rc::new(Devices { ui: ui.clone(), win: win.clone(), list: gtk::ListBox::new() });
    devices.list.set_selection_mode(gtk::SelectionMode::None);
    devices.list.add_css_class("boxed-list");
    devices.refill();
    root.append(&devices.list);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let search = gtk::Button::with_label("Search network");
    let status = note("");
    status.set_hexpand(true);
    row.append(&search);
    row.append(&status);
    root.append(&row);
    search.connect_clicked(move |b| {
        b.set_sensitive(false);
        status.set_text("Searching the network…");
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::dlna::devices().map_err(|e| format!("{e:#}")));
        });
        let (b, devices, status) = (b.clone(), devices.clone(), status.clone());
        glib::timeout_add_local(Duration::from_millis(100), move || {
            let result = match rx.try_recv() {
                Ok(r) => r,
                Err(TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(TryRecvError::Disconnected) => Err("the search stopped".to_string()),
            };
            b.set_sensitive(true);
            status.set_text(&match result {
                Ok(found) if found.is_empty() => "No DLNA device answered. Check that it is switched on and on this network.".to_string(),
                Ok(found) => devices.add(found),
                Err(e) => format!("Search failed: {e}"),
            });
            glib::ControlFlow::Break
        });
    });

    // DSD.
    let root = page(8);
    tabs.append_page(&root, Some(&gtk::Label::new(Some("DSD"))));
    root.append(&heading("DSD output sample rate"));
    root.append(&note("The rate DSD (SACD, DSF, DFF and WavPack) is played at as PCM, on this computer's outputs. It is resampled once, straight to this rate. 352.8 kHz is what DSD64 is unpacked to, and isn't resampled. Choose a rate your device accepts. DLNA devices, phones and the converter don't use this setting. A change is used from the next track."));
    let names: Vec<String> = std::iter::once("Automatic: 176.4 kHz (192 kHz for DSD of the 48 kHz family)".to_string()).chain(RATES.iter().map(|r| format!("{} kHz", *r as f64 / 1000.0))).collect();
    let dsd_rate = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
    dsd_rate.set_selected(RATES.iter().position(|r| *r == current.dsd_rate).map_or(0, |i| i as u32 + 1));
    root.append(&dsd_rate);

    // Threads.
    root.append(&heading("DSD Threaded Playback"));
    root.append(&note("Shares the heavy work of DSD out over up to four processor cores, for processors that are too slow for it on one. What is heard is the same either way. Other formats are always decoded on one core. A change is used from the next track."));
    if let Some(n) = override_note("BARFOO_THREADED") {
        root.append(&n);
    }
    let threaded = gtk::CheckButton::with_label("Use several cores");
    threaded.set_active(!current.one_thread);
    root.append(&threaded);

    let problems = super::problems::Tab::new(&win);
    let log_page = tabs.append_page(&problems.root, Some(&gtk::Label::new(Some("Decode Problem Log"))));
    {
        // Read the log each time it is shown; its problems then count as seen.
        let ui = ui.clone();
        tabs.connect_switch_page(move |_, _, n| {
            if n == log_page {
                problems.fill();
                ui.problems.seen();
            }
        });
    }
    if log {
        tabs.set_current_page(Some(log_page));
    }

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&tabs);
    let bbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bbox.set_halign(gtk::Align::End);
    for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
        m(&bbox, 14);
    }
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
        let (ui, w) = (ui.clone(), win.clone());
        save.connect_clicked(move |_| {
            let dev = match device.selected() {
                0 => String::new(),
                i if i == other_index => custom.text().trim().to_string(),
                i => ports[i as usize - 1].device.clone(),
            };
            let layout = (atmos.selected() as usize).checked_sub(1).map_or(String::new(), |i| crate::atmos::LAYOUTS[i].0.to_string());
            let rate = (dsd_rate.selected() as usize).checked_sub(1).map_or(0, |i| RATES[i]);
            let s = Settings { library: folders.folders.borrow().clone(), device: dev, cdrom: cdrom.text().trim().to_string(), atmos: layout, one_thread: !threaded.is_active(), dsd_rate: rate, ..config::settings() };
            match config::save(&s) {
                Ok(()) => {
                    iso.save(&ui);
                    w.close();
                }
                Err(e) => {
                    gtk::AlertDialog::builder().message(format!("Could not save the settings to {}: {e}", config::path().display())).modal(true).build().show(Some(&w));
                }
            }
        });
    }
    win.present();
}
