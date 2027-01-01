//! The Settings window (right-click > Settings), in tabs: library folders, outputs, resampling and DSD, which
//! `config::change` keeps in the settings file, ISO Track Loading (`isoload`) and the decode
//! problem log (`problems`).

use super::parts::{self, alert, button_row, closes, drop_down, label, margins, name_row, note, padded, rate_names, window};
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

/// The same SoX presets, remembered independently for playback and conversion.
pub(super) fn precision_dropdown(bits: u8) -> gtk::DropDown {
    let names: Vec<_> = config::PRECISIONS.iter().map(|b| match b {
        20 => "20-bit (High Quality)".to_string(),
        28 => "28-bit (Very High Quality, default)".to_string(),
        _ => format!("{b}-bit"),
    }).collect();
    let precision = drop_down(&names);
    precision.set_selected(config::PRECISIONS.iter().position(|b| *b == bits).unwrap_or(3) as u32);
    precision
}

pub(super) fn selected_precision(dropdown: &gtk::DropDown) -> u8 {
    config::PRECISIONS.get(dropdown.selected() as usize).copied().unwrap_or(28)
}

fn heading(text: &str) -> gtk::Label {
    let l = parts::heading(text);
    l.set_margin_top(6);
    l
}

/// A warning that an environment variable overrides the setting, when one does.
fn override_note(root: &gtk::Box, env: &str) {
    if let Some(v) = config::overridden(env) {
        let l = note(&format!("{env} is set ({v}): it is used instead of this setting while it is set."));
        l.remove_css_class("dim-label");
        l.add_css_class("warning");
        root.append(&l);
    }
}

/// A row of a list, and the button at its end that takes it out.
fn list_row(remove: &str) -> (gtk::Box, gtk::Button) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_margin_top(3);
    row.set_margin_bottom(3);
    row.set_margin_start(8);
    row.set_margin_end(4);
    let b = gtk::Button::from_icon_name("list-remove-symbolic");
    b.set_tooltip_text(Some(remove));
    b.add_css_class("flat");
    (row, b)
}

/// Change and save the settings, or say over `win` why that failed.
fn save(win: &gtk::Window, change: impl FnOnce(&mut Settings)) -> bool {
    let saved = config::change(change);
    if let Err(e) = &saved {
        alert(win, &format!("Could not save the settings to {}: {e}", config::path().display()), None);
    }
    saved.is_ok()
}

/// The library folder list: rows of folder + Remove, kept in step with `folders`.
struct Folders {
    folders: RefCell<Vec<String>>,
    list: gtk::ListBox,
}

impl Folders {
    fn refill(self: &Rc<Self>) {
        self.list.remove_all();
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
            let (row, remove) = list_row("Remove this folder");
            let label = label(f);
            label.set_hexpand(true);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            // Asked on a thread: a share that is out of reach takes its time to say so.
            let (path, shown) = (config::expand(f), label.downgrade());
            parts::background(move || path.is_dir(), move |there| {
                if let Some(label) = shown.upgrade().filter(|_| !there) {
                    label.set_tooltip_text(Some("This folder can't be found right now."));
                    label.add_css_class("dim-label");
                }
            });
            row.append(&label);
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
        self.list.remove_all();
        let devices = config::settings().dlna_devices;
        self.list.set_visible(!devices.is_empty());
        for d in devices {
            let (row, remove) = list_row("Remove this device from the outputs");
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
            let me = self.clone();
            remove.connect_clicked(move |_| {
                me.save(|s| {
                    s.dlna_devices.retain(|x| x.id != d.id);
                    s.dlna_names.retain(|(id, _)| *id != d.id);
                    if s.dlna_renderer == d.name {
                        s.dlna_renderer.clear();
                    }
                });
            });
            row.append(&remove);
            self.list.append(&row);
        }
    }

    /// Ask for a name to show instead of the device's own, which stays as it is.
    fn rename(self: &Rc<Self>, d: &crate::dlna::Device) {
        let dialog = window(&self.win, "Rename device", 400, -1);
        dialog.set_resizable(false);
        let root = padded(10);
        let (row, entry, ok) = name_row(&d.label());
        entry.set_placeholder_text(Some(&d.name));
        root.append(&row);
        root.append(&note(&format!("Only barfoo uses this name. Leave it empty to go back to the device's own: {}", d.name)));
        dialog.set_child(Some(&root));
        dialog.set_default_widget(Some(&ok));
        let (me, w, e, d) = (self.clone(), dialog.clone(), entry.clone(), d.clone());
        ok.connect_clicked(move |_| {
            let name = e.text().trim().to_string();
            w.close();
            me.save(|s| {
                s.dlna_names.retain(|(id, _)| *id != d.id);
                if !name.is_empty() && name != d.name {
                    s.dlna_names.push((d.id.clone(), name));
                }
            });
        });
        dialog.present();
        entry.grab_focus();
    }

    /// Add what a search found. Devices found before stay: one may only be switched off.
    fn add(self: &Rc<Self>, found: Vec<crate::dlna::Renderer>) -> String {
        let mut new = 0;
        let saved = self.save(|s| new = crate::dlna::merge(s, found));
        match (saved, new) {
            (false, _) => String::new(),
            (_, 0) => "No new devices.".to_string(),
            (_, 1) => "1 new device, now in the list of outputs.".to_string(),
            (_, n) => format!("{n} new devices, now in the list of outputs."),
        }
    }

    fn save(self: &Rc<Self>, change: impl FnOnce(&mut Settings)) -> bool {
        let saved = save(&self.win, change);
        self.refill();
        self.ui.refresh_outputs();
        saved
    }
}

/// Open the window, at the decode problem log if `log`, else at the first tab.
pub fn open(ui: &Rc<Ui>, log: bool) {
    let current = config::settings();
    let win = window(&ui.win, "Settings", 900, 620);
    let tabs = gtk::Notebook::new();
    tabs.set_vexpand(true);
    // The look of the playlist tabs (the style is in ui.rs).
    tabs.add_css_class("folders");

    // Library folders.
    let root = padded(8);
    tabs.append_page(&root, Some(&gtk::Label::new(Some("Library"))));
    root.append(&heading("Library folders"));
    root.append(&note("The folders the remote app can browse and add music from."));
    override_note(&root, "BARFOO_LIBRARY");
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
    root.append(&heading("Playlists"));
    let empty = gtk::CheckButton::with_label("Empty all playlists when barfoo closes");
    empty.set_tooltip_text(Some("The playlists themselves stay, and no music file is touched. To empty only some, untick this and tick Clear playlist on close in the menu of their tabs."));
    empty.set_active(ui.db.borrow().empties_on_close());
    root.append(&empty);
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
    let root = padded(8);
    let scroll = gtk::ScrolledWindow::builder().child(&root).hscrollbar_policy(gtk::PolicyType::Never).build();
    tabs.append_page(&scroll, Some(&gtk::Label::new(Some("Outputs"))));
    root.append(&heading(if cfg!(any(windows, target_os = "macos")) { "Exclusive output device" } else { "HDMI output device" }));
    root.append(&note(if cfg!(windows) {
        "The device barfoo takes over, bypassing the Windows mixer, when the output is Exclusive. A change is used the next time barfoo starts."
    } else if cfg!(target_os = "macos") {
        "The device barfoo takes over, bypassing the macOS mixer, when the output is Exclusive. A change is used the next time barfoo starts."
    } else {
        "The ALSA device barfoo plays to when the output is HDMI. A change is used the next time barfoo starts."
    }));
    override_note(&root, "BARFOO_DEVICE");
    let ports = crate::output::hdmi_ports();
    let mut labels = vec!["Automatic: the connected HDMI output with the most channels".to_string()];
    for p in &ports {
        labels.push(match (p.connected, p.monitor.is_empty()) {
            (true, false) => format!("{}: {} ({} channels)", p.device, p.monitor, p.channels),
            (true, true) => format!("{}: connected ({} channels)", p.device, p.channels),
            (false, _) => format!("{}: nothing connected", p.device),
        });
    }
    labels.push(if cfg!(any(windows, target_os = "macos")) { "Other device…" } else { "Other ALSA device…" }.to_string());
    let other_index = labels.len() as u32 - 1;
    let device = drop_down(&labels);
    let custom = gtk::Entry::builder().placeholder_text(if cfg!(windows) {
        "Device name as Windows shows it, or default"
    } else if cfg!(target_os = "macos") {
        "Device name as macOS shows it, or default"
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

    // Dolby Atmos.
    root.append(&heading("Dolby Atmos"));
    root.append(&note("What Atmos in TrueHD is rendered for, by barfoo's own renderer: on every output, and when converting. Off plays the ordinary 5.1 or 7.1 channels of the same stream, bit for bit. HDMI passthrough leaves Atmos to the receiver either way. A change is used from the next track."));
    override_note(&root, "BARFOO_ATMOS");
    let names: Vec<&str> = std::iter::once("Off").chain(crate::atmos::LAYOUTS.iter().map(|l| l.1)).collect();
    let atmos = gtk::DropDown::from_strings(&names);
    atmos.set_selected(crate::atmos::LAYOUTS.iter().position(|l| l.0 == current.atmos).map_or(0, |i| i as u32 + 1));
    root.append(&atmos);

    // DLNA devices.
    root.append(&heading("DLNA devices"));
    root.append(&note("Network amplifiers, streamers and TVs. Search to find them: each one is then offered in the list of outputs. This takes effect at once."));
    override_note(&root, "BARFOO_RENDERER");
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

    // Resampling.
    let root = padded(8);
    tabs.append_page(&root, Some(&gtk::Label::new(Some("Resampling"))));
    root.append(&heading("Target sample rate"));
    root.append(&note("Choose a PCM rate your audio device supports. Tracks already at the target rate play unchanged."));
    let target = drop_down(&rate_names("Original sample rate"));
    target.set_selected(RATES.iter().position(|r| *r == current.resampling.rate).map_or(0, |i| i as u32 + 1));
    root.append(&target);
    let keep_lower = gtk::CheckButton::with_label("Leave audio below the target sample rate unchanged");
    keep_lower.set_active(current.resampling.keep_lower);
    keep_lower.set_sensitive(target.selected() != 0);
    root.append(&keep_lower);
    {
        let check = keep_lower.clone();
        target.connect_selected_notify(move |d| check.set_sensitive(d.selected() != 0));
    }
    root.append(&note("Clear this box to upsample lower rates. Higher rates are always reduced to the selected target."));
    root.append(&heading("Resampling precision"));
    let precision = precision_dropdown(current.resampling.precision);
    root.append(&precision);
    root.append(&note("Precision controls the SoX filter for PCM and DSD playback. It does not change the output bit depth. Choose the DSD output rate on the DSD tab."));
    root.append(&note("Changes apply to new tracks on this computer. Passthrough, DLNA, phone streaming and file conversion keep their own settings."));

    // DSD.
    let root = padded(8);
    tabs.append_page(&root, Some(&gtk::Label::new(Some("DSD"))));
    root.append(&heading("DSD output sample rate"));
    root.append(&note("The rate DSD (SACD, DSF, DFF and WavPack) is played at as PCM, on this computer's outputs. It is resampled once, straight to this rate. 352.8 kHz is what DSD64 is unpacked to, and isn't resampled. Choose a rate your device accepts. DLNA devices, phones and the converter don't use this setting. A change is used from the next track."));
    let dsd_rate = drop_down(&rate_names("Automatic: 176.4 kHz (192 kHz for DSD of the 48 kHz family)"));
    dsd_rate.set_selected(RATES.iter().position(|r| *r == current.dsd_rate).map_or(0, |i| i as u32 + 1));
    root.append(&dsd_rate);

    // Threads.
    root.append(&heading("DSD Threaded Playback"));
    root.append(&note("Shares the heavy work of DSD out over up to four processor cores, for processors that are too slow for it on one. What is heard is the same either way. Other formats are always decoded on one core. A change is used from the next track."));
    override_note(&root, "BARFOO_THREADED");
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
    let (bbox, [cancel, ok]) = button_row(["Cancel", "Save"]);
    margins(&bbox, 14);
    root.append(&bbox);
    win.set_child(Some(&root));
    closes(&cancel, &win);
    {
        let w = win.clone();
        let ui = ui.clone();
        ok.connect_clicked(move |_| {
            let dev = match device.selected() {
                0 => String::new(),
                i if i == other_index => custom.text().trim().to_string(),
                i => ports[i as usize - 1].device.clone(),
            };
            let layout = (atmos.selected() as usize).checked_sub(1).map_or(String::new(), |i| crate::atmos::LAYOUTS[i].0.to_string());
            let rate = (dsd_rate.selected() as usize).checked_sub(1).map_or(0, |i| RATES[i]);
            let resampling = config::Resampling {
                rate: (target.selected() as usize).checked_sub(1).map_or(0, |i| RATES[i]),
                precision: selected_precision(&precision),
                keep_lower: keep_lower.is_active(),
            };
            let library = folders.folders.borrow().clone();
            let change = |s: &mut Settings| *s = Settings { resampling, library, device: dev, atmos: layout, one_thread: !threaded.is_active(), dsd_rate: rate, ..std::mem::take(s) };
            if save(&w, change) {
                ui.db.borrow().set_empties_on_close(empty.is_active());
                iso.save();
                w.close();
            }
        });
    }
    win.present();
}
