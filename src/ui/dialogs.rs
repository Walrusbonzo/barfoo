//! The Converter, Properties and File Operations dialogs, laid out after foobar2000's.

use super::actions::{each, read_first, SHOW_EVERY};
use super::Ui;
use crate::convert::{self, Codec, InputGain, OutputScan, Progress, Settings};
use crate::fileops::{self, Op};
use crate::tags;
use crate::titlefmt::Fields;
use crate::track::{fmt_time, Track};
use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Duration;

fn window(ui: &Ui, title: &str, width: i32) -> gtk::Window {
    gtk::Window::builder().title(title).transient_for(&ui.win).modal(true).default_width(width).build()
}

fn grid() -> gtk::Grid {
    let g = gtk::Grid::builder().row_spacing(8).column_spacing(12).build();
    for m in [gtk::Grid::set_margin_top, gtk::Grid::set_margin_bottom, gtk::Grid::set_margin_start, gtk::Grid::set_margin_end] {
        m(&g, 14);
    }
    g
}

fn label(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    l
}

fn row(g: &gtk::Grid, r: i32, name: &str, w: &impl IsA<gtk::Widget>) {
    g.attach(&label(name), 0, r, 1, 1);
    w.set_hexpand(true);
    g.attach(w, 1, r, 2, 1);
}

fn buttons(ok: &str) -> (gtk::Box, gtk::Button, gtk::Button) {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    b.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let go = gtk::Button::with_label(ok);
    go.add_css_class("suggested-action");
    b.append(&cancel);
    b.append(&go);
    (b, cancel, go)
}

fn message(ui: &Ui, text: &str) {
    let d = gtk::AlertDialog::builder().message(text).modal(true).build();
    d.show(Some(&ui.win));
}

/// Pick a folder into `entry`.
fn choose_folder(ui: &Ui, parent: &gtk::Window, entry: &gtk::Entry) {
    let d = gtk::FileDialog::builder().title("Choose folder").modal(true).build();
    if let Ok(cur) = PathBuf::from(entry.text().as_str()).canonicalize() {
        d.set_initial_folder(Some(&gio::File::for_path(cur)));
    }
    let e = entry.clone();
    let _ = ui;
    d.select_folder(Some(parent), gio::Cancellable::NONE, move |r| {
        if let Some(p) = r.ok().and_then(|f| f.path()) {
            e.set_text(&p.to_string_lossy());
        }
    });
}

use crate::config::home;

/// Remembered dialog choices.
struct Remember<'a>(&'a Ui, &'static str);

impl Remember<'_> {
    fn get(&self, key: &str) -> Option<String> {
        self.0.db.borrow().setting(&format!("{}.{key}", self.1))
    }
    fn num(&self, key: &str, default: u32) -> u32 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
    }
    fn set(&self, key: &str, value: impl ToString) {
        self.0.db.borrow().set_setting(&format!("{}.{key}", self.1), &value.to_string());
    }
}

// ---------------------------------------------------------------------------------------
// Converter

/// The converter dialog.
pub fn convert(ui: &Rc<Ui>) {
    let tracks: Vec<Track> = ui.selected().iter().map(|t| (**t).clone()).collect();
    if tracks.is_empty() {
        return message(ui, "Select the tracks to convert first.");
    }
    let mem = Remember(ui, "convert");
    let what = format!("{} track{}", tracks.len(), if tracks.len() == 1 { "" } else { "s" });
    let win = window(ui, &format!("Convert {what}"), 760);
    win.set_resizable(true);
    // Opens at the size it was last left at.
    win.set_default_size(mem.num("width", 760) as i32, mem.num("height", 680) as i32);
    {
        let ui = ui.clone();
        win.connect_close_request(move |w| {
            let mem = Remember(&ui, "convert");
            if w.width() > 0 && w.height() > 0 && !w.is_maximized() {
                mem.set("width", w.width());
                mem.set("height", w.height());
            }
            glib::Propagation::Proceed
        });
    }
    let g = grid();

    let codec_names: Vec<&str> = convert::CODECS.iter().map(|c| c.1).collect();
    let codec = gtk::DropDown::from_strings(&codec_names);
    codec.set_selected(mem.num("codec", 0).min(codec_names.len() as u32 - 1));
    let quality = gtk::DropDown::from_strings(&[]);
    let set_qualities = {
        let (quality, mem_q) = (quality.clone(), Rc::new(RefCell::new(BTreeMap::<u32, u32>::new())));
        let mem = Remember(ui, "convert");
        for i in 0..convert::CODECS.len() as u32 {
            if let Some(v) = mem.get(&format!("qual{i}")).and_then(|v| v.parse().ok()) {
                mem_q.borrow_mut().insert(i, v);
            }
        }
        move |c: u32| {
            // A codec beyond the list (none chosen) counts as the first, as `settings` takes it.
            let (names, default) = convert::CODECS.get(c as usize).unwrap_or(&convert::CODECS[0]).0.qualities();
            quality.set_model(Some(&gtk::StringList::new(names)));
            quality.set_selected(mem_q.borrow().get(&c).copied().unwrap_or(default as u32).min(names.len() as u32 - 1));
        }
    };
    set_qualities(codec.selected());

    // WavPack only: hidden for the others.
    let mut hybrid_names = vec!["Off (lossless)".to_string()];
    hybrid_names.extend(convert::HYBRID_KBPS.iter().map(|k| format!("{k} kbps per stereo pair")));
    let hybrid = gtk::DropDown::from_strings(&hybrid_names.iter().map(String::as_str).collect::<Vec<_>>());
    hybrid.set_selected(mem.num("hybrid", 0).min(hybrid_names.len() as u32 - 1));
    hybrid.set_tooltip_text(Some("A lossy WavPack file of about this bitrate, which plays by itself."));
    let correction = gtk::CheckButton::with_label("Correction file (.wvc): with it beside the .wv it is lossless");
    correction.set_active(mem.num("correction", 1) == 1);

    let mut bit_names = vec!["As source".to_string()];
    bit_names.extend(convert::BITS.iter().map(|b| format!("{b}-bit")));
    let bits = gtk::DropDown::from_strings(&bit_names.iter().map(String::as_str).collect::<Vec<_>>());
    bits.set_selected(mem.num("bits", 0).min(bit_names.len() as u32 - 1));
    let mut rate_names = vec!["As source".to_string()];
    rate_names.extend(convert::RATES.iter().map(|r| format!("{} kHz", *r as f64 / 1000.0)));
    let rate = gtk::DropDown::from_strings(&rate_names.iter().map(String::as_str).collect::<Vec<_>>());
    rate.set_selected(mem.num("rate", 0).min(rate_names.len() as u32 - 1));
    let mut layout_names = vec!["As source"];
    layout_names.extend(convert::LAYOUTS.iter().map(|l| l.0));
    let layout = gtk::DropDown::from_strings(&layout_names);
    layout.set_selected(mem.num("layout", 0).min(layout_names.len() as u32 - 1));

    let downmix = gtk::DropDown::from_strings(&["Normalised, no clipping (ITU coefficients)", "foobar2000 (unnormalised, LFE mixed in)"]);
    downmix.set_selected(mem.num("downmix", 0).min(1));
    downmix.set_tooltip_text(Some("How 5.1 and 7.1 fold down to stereo or mono. foobar2000's table can clip on loud material."));
    let in_gain = gtk::DropDown::from_strings(&["Off", "Apply track gain", "Apply album gain"]);
    in_gain.set_selected(mem.num("in_gain", 0).min(2));
    in_gain.set_tooltip_text(Some(
        "Sets the level of the audio going to the encoder from the source's ReplayGain tags (album gain falls back to \
         track gain). The output then gets no ReplayGain tags from the source, as they no longer apply.",
    ));
    let clip = gtk::CheckButton::with_label("Prevent clipping (hold the gain down so the peak fits)");
    clip.set_active(mem.num("clip", 1) == 1);
    let scan = gtk::DropDown::from_strings(&["Off", "Track gain", "Track and album gain (albums by tags)"]);
    scan.set_selected(mem.num("scan", 0).min(2));
    scan.set_tooltip_text(Some(
        "After converting, measure the new files and write ReplayGain tags into them, as the ReplayGain scan does.",
    ));
    let dest_kind = gtk::DropDown::from_strings(&["Specify folder", "Source track folder"]);
    dest_kind.set_selected(mem.num("dest", 0).min(1));
    let folder = gtk::Entry::new();
    folder.set_text(&mem.get("folder").unwrap_or_else(|| home().join("Music/Converted").to_string_lossy().into_owned()));
    let choose = gtk::Button::with_label("Choose…");
    let pattern = gtk::Entry::new();
    pattern.set_text(&mem.get("pattern").unwrap_or_else(|| convert::DEFAULT_PATTERN.into()));
    // Every output file, one per line, in a list that grows with the window.
    let preview = gtk::TextView::builder().editable(false).cursor_visible(false).monospace(true).wrap_mode(gtk::WrapMode::None).build();
    preview.buffer().set_text("Reading tags…");
    let preview_scroll = gtk::ScrolledWindow::builder().child(&preview).vexpand(true).hexpand(true).min_content_height(160).build();
    let exists = gtk::DropDown::from_strings(&["Skip existing files", "Overwrite existing files"]);
    exists.set_selected(mem.num("overwrite", 0).min(1));

    row(&g, 0, "Output format", &codec);
    row(&g, 1, "Quality", &quality);
    row(&g, 2, "Hybrid (lossy)", &hybrid);
    let hybrid_label = g.child_at(0, 2);
    g.attach(&correction, 1, 3, 2, 1);
    row(&g, 4, "Output bit depth", &bits);
    row(&g, 5, "Sample rate", &rate);
    row(&g, 6, "Channels", &layout);
    row(&g, 7, "Downmix", &downmix);
    let downmix_label = g.child_at(0, 7);
    row(&g, 8, "ReplayGain on input", &in_gain);
    g.attach(&clip, 1, 9, 2, 1);
    row(&g, 10, "ReplayGain scan of output", &scan);
    g.attach(&gtk::Separator::new(gtk::Orientation::Horizontal), 0, 11, 3, 1);
    row(&g, 12, "Output path", &dest_kind);
    g.attach(&label("Folder"), 0, 13, 1, 1);
    folder.set_hexpand(true);
    g.attach(&folder, 1, 13, 1, 1);
    g.attach(&choose, 2, 13, 1, 1);
    row(&g, 14, "File name", &pattern);
    g.attach(&label("Output files"), 0, 15, 1, 1);
    g.attach(&preview_scroll, 1, 15, 2, 1);
    row(&g, 16, "If a file exists", &exists);
    let note = label("Changed audio is worked on in 64-bit float and dithered (TPDF) when the bit depth goes down. \
                      MP3 and AAC take 24-bit input; MP3 is limited to stereo at 48 kHz, AAC to 96 kHz.");
    note.set_wrap(true);
    note.add_css_class("dim-label");
    g.attach(&note, 0, 17, 3, 1);
    let (bbox, cancel, go) = buttons("Convert");
    g.attach(&bbox, 0, 18, 3, 1);
    win.set_child(Some(&g));

    // Tags of every track, read in the background (they can be many, on the NAS).
    let all_fields: Rc<RefCell<Option<Vec<Fields>>>> = Rc::default();
    let settings = {
        let (codec, quality, bits, rate, layout, downmix, dest_kind, folder, pattern, exists) =
            (codec.clone(), quality.clone(), bits.clone(), rate.clone(), layout.clone(), downmix.clone(), dest_kind.clone(), folder.clone(), pattern.clone(), exists.clone());
        let (in_gain, clip, scan) = (in_gain.clone(), clip.clone(), scan.clone());
        let (hybrid, correction) = (hybrid.clone(), correction.clone());
        // A codec, bit depth, rate or layout beyond its list (none chosen) counts as the
        // list's first entry: FLAC, or "As source".
        Rc::new(move || Settings {
            codec: convert::CODECS.get(codec.selected() as usize).unwrap_or(&convert::CODECS[0]).0,
            quality: quality.selected() as usize,
            hybrid: (hybrid.selected() as usize)
                .checked_sub(1)
                .and_then(|i| convert::HYBRID_KBPS.get(i))
                .map(|&kbps| convert::Hybrid { kbps, correction: correction.is_active() }),
            bits: (bits.selected() as usize).checked_sub(1).and_then(|i| convert::BITS.get(i).copied()),
            rate: (rate.selected() as usize).checked_sub(1).and_then(|i| convert::RATES.get(i).copied()),
            layout: (layout.selected() as usize).checked_sub(1).filter(|i| *i < convert::LAYOUTS.len()),
            foobar_downmix: downmix.selected() == 1,
            folder: (dest_kind.selected() == 0).then(|| PathBuf::from(folder.text().as_str())),
            pattern: pattern.text().to_string(),
            overwrite: exists.selected() == 1,
            input_gain: [InputGain::Off, InputGain::Track, InputGain::Album][in_gain.selected().min(2) as usize],
            prevent_clipping: clip.is_active(),
            scan_output: [OutputScan::Off, OutputScan::Tracks, OutputScan::Albums][scan.selected().min(2) as usize],
        })
    };
    let refresh = {
        let (settings, preview, folder, choose, bits, tracks, ff) = (settings.clone(), preview.clone(), folder.clone(), choose.clone(), bits.clone(), tracks.clone(), all_fields.clone());
        let (downmix, downmix_label) = (downmix.clone(), downmix_label.clone());
        let (hybrid, hybrid_label, correction) = (hybrid.clone(), hybrid_label.clone(), correction.clone());
        Rc::new(move || {
            let s = settings();
            // The downmix choice matters whenever some track loses channels: a smaller
            // layout picked, or MP3 (stereo at most) given a surround track.
            let target = match (s.layout, s.codec) {
                (Some(i), Codec::Mp3) => convert::LAYOUTS[i].1.len().min(2),
                (Some(i), _) => convert::LAYOUTS[i].1.len(),
                (None, Codec::Mp3) => 2,
                (None, _) => usize::MAX,
            };
            let folds = tracks.iter().any(|t| t.channels as usize > target);
            downmix.set_visible(folds);
            if let Some(l) = &downmix_label {
                l.set_visible(folds);
            }
            let wavpack = s.codec == Codec::WavPack;
            hybrid.set_visible(wavpack);
            if let Some(l) = &hybrid_label {
                l.set_visible(wavpack);
            }
            correction.set_visible(wavpack && s.hybrid.is_some());
            folder.set_sensitive(s.folder.is_some());
            choose.set_sensitive(s.folder.is_some());
            bits.set_sensitive(!s.codec.lossy());
            if let Some(fields) = ff.borrow().as_ref() {
                let text: Vec<String> = tracks.iter().zip(fields).map(|(t, f)| convert::output_path(t, f, &s).to_string_lossy().into_owned()).collect();
                preview.buffer().set_text(&text.join("\n"));
            }
        })
    };
    {
        let (tx, rx) = channel();
        let list = tracks.clone();
        std::thread::spawn(move || {
            let _ = tx.send(list.iter().map(tags::fields).collect::<Vec<_>>());
        });
        let (ff, r) = (all_fields.clone(), refresh.clone());
        glib::timeout_add_local(Duration::from_millis(50), move || match rx.try_recv() {
            Ok(f) => {
                *ff.borrow_mut() = Some(f);
                r();
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(_) => glib::ControlFlow::Break,
        });
    }
    {
        let (r, sq) = (refresh.clone(), set_qualities);
        codec.connect_selected_notify(move |d| {
            sq(d.selected());
            r();
        });
    }
    for d in [&dest_kind, &layout, &hybrid] {
        let r = refresh.clone();
        d.connect_selected_notify(move |_| r());
    }
    // Clipping only matters when a gain is applied.
    clip.set_sensitive(in_gain.selected() > 0);
    {
        let clip = clip.clone();
        in_gain.connect_selected_notify(move |d| clip.set_sensitive(d.selected() > 0));
    }
    for e in [&folder, &pattern] {
        let r = refresh.clone();
        e.connect_changed(move |_| r());
    }
    refresh();
    {
        let (ui, w, f) = (ui.clone(), win.clone(), folder.clone());
        choose.connect_clicked(move |_| choose_folder(&ui, &w, &f));
    }
    {
        let w = win.clone();
        cancel.connect_clicked(move |_| w.close());
    }
    {
        let (ui, w) = (ui.clone(), win.clone());
        let (codec, quality, bits, rate, layout, downmix, dest_kind, folder, pattern, exists) =
            (codec.clone(), quality.clone(), bits.clone(), rate.clone(), layout.clone(), downmix.clone(), dest_kind.clone(), folder.clone(), pattern.clone(), exists.clone());
        let (in_gain, clip, scan) = (in_gain.clone(), clip.clone(), scan.clone());
        let (hybrid, correction) = (hybrid.clone(), correction.clone());
        go.connect_clicked(move |_| {
            let s = settings();
            if s.pattern.trim().is_empty() {
                return message(&ui, "The file name pattern is empty.");
            }
            let mem = Remember(&ui, "convert");
            mem.set("codec", codec.selected());
            mem.set(&format!("qual{}", codec.selected()), quality.selected());
            mem.set("hybrid", hybrid.selected());
            mem.set("correction", correction.is_active() as u32);
            mem.set("bits", bits.selected());
            mem.set("rate", rate.selected());
            mem.set("layout", layout.selected());
            mem.set("downmix", downmix.selected());
            mem.set("dest", dest_kind.selected());
            mem.set("folder", folder.text());
            mem.set("pattern", pattern.text());
            mem.set("overwrite", exists.selected());
            mem.set("in_gain", in_gain.selected());
            mem.set("clip", clip.is_active() as u32);
            mem.set("scan", scan.selected());
            w.close();
            run_conversion(&ui, tracks.clone(), s);
        });
    }
    win.present();
}

fn run_conversion(ui: &Rc<Ui>, tracks: Vec<Track>, s: Settings) {
    let n = tracks.len();
    let win = window(ui, "Converting", 680);
    win.set_modal(false);
    win.set_default_height(420);
    let g = grid();
    let status = label(&format!("Converting {n} track{}…", if n == 1 { "" } else { "s" }));
    let bar = gtk::ProgressBar::new();
    bar.set_show_text(true);
    let log = gtk::TextView::builder().editable(false).cursor_visible(false).monospace(true).wrap_mode(gtk::WrapMode::WordChar).build();
    let scroll = gtk::ScrolledWindow::builder().child(&log).vexpand(true).hexpand(true).min_content_height(120).build();
    let bbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bbox.set_halign(gtk::Align::End);
    let open = gtk::Button::with_label("Open folder");
    let to_playlist = gtk::Button::with_label("Add to new playlist");
    to_playlist.set_visible(false);
    open.set_visible(false);
    let stop = gtk::Button::with_label("Cancel");
    bbox.append(&to_playlist);
    bbox.append(&open);
    bbox.append(&stop);
    g.attach(&status, 0, 0, 1, 1);
    g.attach(&bar, 0, 1, 1, 1);
    g.attach(&scroll, 0, 2, 1, 1);
    g.attach(&bbox, 0, 3, 1, 1);
    win.set_child(Some(&g));
    win.present();

    let cancel = Arc::new(AtomicBool::new(false));
    let rx = convert::spawn(tracks.clone(), s.clone(), cancel.clone());
    let finished = Rc::new(Cell::new(false));
    {
        let (cancel, finished, w) = (cancel.clone(), finished.clone(), win.clone());
        stop.connect_clicked(move |_| {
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
    if let Some(folder) = s.folder.clone() {
        open.connect_clicked(move |_| {
            super::actions::show_folder(&folder);
        });
    }
    // Converted files in the order of the source tracks, for "Add to new playlist".
    let outputs: Rc<RefCell<Vec<Option<PathBuf>>>> = Rc::new(RefCell::new(vec![None; n]));
    {
        let (ui, outputs, s) = (ui.clone(), outputs.clone(), s.clone());
        to_playlist.connect_clicked(move |b| {
            let paths: Vec<PathBuf> = outputs.borrow().iter().flatten().cloned().collect();
            if paths.is_empty() {
                return;
            }
            let name = match &s.folder {
                Some(f) => format!("Converted: {}", f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
                None => "Converted".to_string(),
            };
            match ui.db.borrow().create_playlist(&name) {
                Ok(id) => {
                    ui.add_tab(id, &name, Vec::new());
                    ui.notebook.set_current_page(Some(ui.notebook.n_pages() - 1));
                    ui.scans.borrow_mut().push(crate::scan::spawn(paths, id, ui.scan_tx.clone()));
                    b.set_sensitive(false);
                    b.set_label("Added");
                }
                Err(e) => message(&ui, &format!("Could not create the playlist: {e:#}")),
            }
        });
    }
    let mut at = vec![0.0f64; n];
    let (mut ok, mut failed) = (0, 0);
    // The ReplayGain scan of the converted files, once it has started: how far.
    let mut scanning: Option<f64> = None;
    let append = {
        let log = log.clone();
        move |text: &str| {
            let buf = log.buffer();
            let mut end = buf.end_iter();
            buf.insert(&mut end, text);
            buf.insert(&mut end, "\n");
        }
    };
    glib::timeout_add_local(Duration::from_millis(100), move || {
        while let Ok(p) = rx.try_recv() {
            match p {
                Progress::At(i, f) => at[i] = f,
                Progress::Done(i, r) => {
                    at[i] = 1.0;
                    let name = tracks[i].display_title();
                    match r {
                        Ok((path, note)) => {
                            outputs.borrow_mut()[i] = Some(path.clone());
                            ok += 1;
                            let note = if note.is_empty() { String::new() } else { format!("  ({note})") };
                            append(&format!("✓ {}{note}", path.display()));
                        }
                        Err(e) => {
                            failed += 1;
                            append(&format!("✗ {name}: {e}"));
                        }
                    }
                }
                Progress::Scanning(f) => scanning = Some(f),
                Progress::Scanned(i, r) => {
                    scanning.get_or_insert(0.0);
                    let name = outputs.borrow()[i]
                        .as_ref()
                        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .unwrap_or_else(|| tracks[i].display_title());
                    match r {
                        Ok(what) => append(&format!("  {name}: {what}")),
                        Err(e) => append(&format!("✗ {name}: {e}")),
                    }
                }
                Progress::Finished => {
                    finished.set(true);
                    let cancelled = cancel.load(Ordering::Relaxed);
                    status.set_text(&format!(
                        "{}: {ok} converted, {failed} failed{}",
                        if cancelled { "Cancelled" } else { "Done" },
                        if ok + failed < n { format!(", {} not started", n - ok - failed) } else { String::new() }
                    ));
                    bar.set_fraction(1.0);
                    stop.set_label("Close");
                    open.set_visible(s.folder.is_some() && ok > 0);
                    to_playlist.set_visible(ok > 0);
                    return glib::ControlFlow::Break;
                }
            }
        }
        if let Some(f) = scanning {
            status.set_text("Scanning the converted files for ReplayGain…");
            bar.set_fraction(f);
            bar.set_text(Some(&format!("ReplayGain scan {:.0}%", f * 100.0)));
        } else {
            let total: f64 = at.iter().sum::<f64>() / n as f64;
            bar.set_fraction(total);
            bar.set_text(Some(&format!("{} of {n} done", ok + failed)));
        }
        glib::ControlFlow::Continue
    });
}

// ---------------------------------------------------------------------------------------
// Properties

const MULTIPLE: &str = "<multiple values>";

pub fn properties(ui: &Rc<Ui>) {
    let all = ui.selected();
    if all.is_empty() {
        return message(ui, "Select the tracks to edit first.");
    }
    let tracks: Vec<Track> = all.iter().filter(|t| tags::taggable(t)).map(|t| (**t).clone()).collect();
    let skipped = all.len() - tracks.len();
    if tracks.is_empty() {
        return message(ui, "Tracks of a cue sheet over a FLAC, MP3, M4A, WavPack or Ogg file can't be tagged here.");
    }
    let list = tracks.clone();
    let read = move |cancel: &AtomicBool| -> Result<(Vec<Fields>, u64), String> {
        let current: Result<Vec<Fields>, String> =
            each(&list, cancel, |t| tags::read_t(t).map_err(|e| format!("Could not read the tags of {}: {e:#}", t.path))).into_iter().collect();
        let size = each(&list, cancel, |t| std::fs::metadata(&t.path).map_or(0, |m| m.len())).iter().sum();
        Ok((current?, size))
    };
    read_first(ui, "Reading tags", read, move |ui, r| match r {
        Ok((current, size)) => properties_window(ui, tracks, skipped, current, size),
        Err(e) => message(ui, &e),
    });
}

/// `current`: each track's tags; `size`: all their files' bytes.
fn properties_window(ui: &Rc<Ui>, tracks: Vec<Track>, skipped: usize, current: Vec<Fields>, size: u64) {
    let title = if tracks.len() == 1 { tracks[0].display_title() } else { format!("{} items", tracks.len()) };
    let read_only = ui.read_only.get();
    let win = window(ui, &format!("Properties - {title}{}", if read_only { " (read only)" } else { "" }), 640);
    // Opens at the size it was last left at.
    let mem = Remember(ui, "properties");
    win.set_default_size(mem.num("width", 640) as i32, mem.num("height", 600) as i32);
    {
        let ui = ui.clone();
        win.connect_close_request(move |w| {
            if w.width() > 0 && w.height() > 0 && !w.is_maximized() {
                let mem = Remember(&ui, "properties");
                mem.set("width", w.width());
                mem.set("height", w.height());
            }
            glib::Propagation::Proceed
        });
    }
    let notebook = gtk::Notebook::new();

    // Metadata: the standard fields always, then whatever else the files carry.
    let mut names: Vec<(String, String)> = tags::STANDARD.iter().map(|(l, f)| (l.to_string(), f.to_string())).collect();
    for f in &current {
        for k in f.keys() {
            if !names.iter().any(|(_, n)| n == k) {
                names.push((k.to_uppercase(), k.clone()));
            }
        }
    }
    let g = gtk::Grid::builder().row_spacing(6).column_spacing(12).margin_top(12).margin_bottom(12).margin_start(14).margin_end(14).build();
    // field -> (entry, edited)
    let entries: Rc<RefCell<Vec<(String, gtk::Entry, Rc<Cell<bool>>)>>> = Rc::default();
    let add_row = {
        let (g, entries, current) = (g.clone(), entries.clone(), current.clone());
        Rc::new(move |label_text: &str, field: &str| {
            let values: Vec<Option<&String>> = current.iter().map(|f| f.get(field)).collect();
            let entry = gtk::Entry::new();
            entry.set_hexpand(true);
            if values.iter().all(|v| *v == values[0]) {
                entry.set_text(values[0].map(String::as_str).unwrap_or(""));
            } else {
                entry.set_placeholder_text(Some(MULTIPLE));
            }
            entry.set_editable(!read_only);
            let edited = Rc::new(Cell::new(false));
            let e2 = edited.clone();
            entry.connect_changed(move |_| e2.set(true));
            let r = entries.borrow().len() as i32;
            g.attach(&label(label_text), 0, r, 1, 1);
            g.attach(&entry, 1, r, 1, 1);
            entries.borrow_mut().push((field.to_string(), entry, edited));
        })
    };
    for (l, f) in &names {
        add_row(l, f);
    }
    let meta = gtk::Box::new(gtk::Orientation::Vertical, 0);
    meta.append(&gtk::ScrolledWindow::builder().child(&g).vexpand(true).build());
    let add_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    add_bar.set_margin_start(14);
    add_bar.set_margin_end(14);
    add_bar.set_margin_bottom(8);
    let new_name = gtk::Entry::builder().placeholder_text("New field name").hexpand(true).build();
    let add = gtk::Button::with_label("Add field");
    add_bar.append(&new_name);
    add_bar.append(&add);
    if !read_only {
        meta.append(&add_bar);
    }
    {
        let (add_row, entries, new_name) = (add_row.clone(), entries.clone(), new_name.clone());
        add.connect_clicked(move |_| {
            let field = new_name.text().trim().to_lowercase();
            if field.is_empty() || tags::TECHNICAL.contains(&field.as_str()) || entries.borrow().iter().any(|(f, _, _)| *f == field) {
                return;
            }
            add_row(&field.to_uppercase(), &field);
            if let Some((_, e, _)) = entries.borrow().last() {
                e.grab_focus();
            }
            new_name.set_text("");
        });
    }
    notebook.append_page(&meta, Some(&gtk::Label::new(Some("Metadata"))));

    // Info: technical properties, read-only.
    let info = gtk::Grid::builder().row_spacing(6).column_spacing(12).margin_top(12).margin_start(14).margin_end(14).build();
    let one = |f: &dyn Fn(&Track) -> String| {
        let v: Vec<String> = tracks.iter().map(f).collect();
        if v.iter().all(|x| *x == v[0]) { v[0].clone() } else { MULTIPLE.into() }
    };
    let total: f64 = tracks.iter().map(|t| t.duration).sum();
    let rows: Vec<(&str, String)> = vec![
        ("Items", tracks.len().to_string()),
        ("Location", one(&|t| t.path.clone())),
        ("Codec", one(&|t| t.codec.to_uppercase())),
        ("Sample rate", one(&|t| format!("{} Hz", t.rate))),
        ("Bits per sample", one(&|t| t.bits.to_string())),
        ("Channels", one(&|t| t.channels.to_string())),
        ("Length", fmt_time(total)),
        ("File size", format!("{:.1} MB", size as f64 / 1e6)),
    ];
    for (r, (k, v)) in rows.iter().enumerate() {
        info.attach(&label(k), 0, r as i32, 1, 1);
        let l = label(v);
        l.set_selectable(true);
        l.set_wrap(true);
        l.set_hexpand(true);
        info.attach(&l, 1, r as i32, 1, 1);
    }
    // Scrolled like the Metadata page, so a long path can't make the window taller than it is.
    let info_scroll = gtk::ScrolledWindow::builder().child(&info).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
    notebook.append_page(&info_scroll, Some(&gtk::Label::new(Some("Info"))));

    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root.append(&notebook);
    if skipped > 0 {
        let l = label(&format!("{skipped} selected track{} can't be tagged (cue sheets over files with tags of their own) and {} left alone.",
            if skipped == 1 { "" } else { "s" }, if skipped == 1 { "is" } else { "are" }));
        l.set_wrap(true);
        l.set_margin_start(14);
        l.add_css_class("dim-label");
        root.append(&l);
    }
    let status = label("");
    status.set_margin_start(14);
    root.append(&status);
    let (bbox, cancel, ok) = buttons("OK");
    if read_only {
        // Playlist mode is read only: look, don't touch.
        ok.set_visible(false);
        cancel.set_label("Close");
    }
    bbox.set_margin_end(14);
    bbox.set_margin_bottom(14);
    root.append(&bbox);
    win.set_child(Some(&root));
    {
        let w = win.clone();
        cancel.connect_clicked(move |_| w.close());
    }
    {
        let (ui, w) = (ui.clone(), win.clone());
        ok.connect_clicked(move |b| {
            // Only fields the user touched are written; the rest keep each file's own value.
            let mut changes = Fields::new();
            for (f, e, edited) in entries.borrow().iter() {
                if edited.get() {
                    changes.insert(f.clone(), e.text().trim().to_string());
                }
            }
            if changes.is_empty() {
                return w.close();
            }
            b.set_sensitive(false);
            status.set_text("Writing tags…");
            let (tracks, current) = (tracks.clone(), current.clone());
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                for (t, cur) in tracks.iter().zip(&current) {
                    let r = tags::write_t(t, cur, &changes).and_then(|_| crate::decode::probe_every(&t.path));
                    let _ = tx.send((t.path.clone(), r.map_err(|e| format!("{e:#}"))));
                }
            });
            let (ui, w, status) = (ui.clone(), w.clone(), status.clone());
            let mut errors = Vec::new();
            let (mut fresh_files, mut shown_at) = (HashMap::new(), std::time::Instant::now());
            glib::timeout_add_local(Duration::from_millis(50), move || loop {
                let got = rx.try_recv();
                if shown_at.elapsed() >= SHOW_EVERY || matches!(got, Err(std::sync::mpsc::TryRecvError::Disconnected)) {
                    ui.apply_reprobe(&std::mem::take(&mut fresh_files));
                    shown_at = std::time::Instant::now();
                }
                match got {
                    // Every row of that file or image, each matched by its track (a disc
                    // edit can also change the linked track in the other area).
                    Ok((path, Ok(fresh))) => {
                        fresh_files.insert(path, fresh);
                    }
                    Ok((path, Err(e))) => errors.push(format!("{path}: {e}")),
                    Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        if errors.is_empty() {
                            w.close();
                        } else {
                            status.set_text("Some files could not be updated.");
                            message(&ui, &format!("Tag update error:\n\n{}", errors.join("\n")));
                        }
                        return glib::ControlFlow::Break;
                    }
                }
            });
        });
    }
    win.present();
}

// ---------------------------------------------------------------------------------------
// File operations

pub fn file_ops(ui: &Rc<Ui>, preset: Option<Op>) {
    let tracks: Vec<Track> = ui.selected().iter().map(|t| (**t).clone()).collect();
    if tracks.is_empty() {
        return message(ui, "Select the files first.");
    }
    read_first(ui, "Reading tags", move |cancel| each(&tracks, cancel, |t| (t.clone(), tags::fields(t))), move |ui, items| {
        file_ops_window(ui, preset, Rc::new(items))
    });
}

fn file_ops_window(ui: &Rc<Ui>, preset: Option<Op>, items: Rc<Vec<(Track, Fields)>>) {
    let mem = Remember(ui, "fileops");
    let win = window(ui, match preset {
        Some(Op::Move) => "Move files",
        Some(Op::Copy) => "Copy files",
        Some(Op::Rename) => "Rename files",
        None => "File operations",
    }, 760);
    win.set_default_height(600);
    let g = grid();
    let op = gtk::DropDown::from_strings(&fileops::OPS.iter().map(|o| o.1).collect::<Vec<_>>());
    let preset_index = preset.and_then(|p| fileops::OPS.iter().position(|o| o.0 == p)).map(|i| i as u32);
    op.set_selected(preset_index.unwrap_or_else(|| mem.num("op", 0).min(fileops::OPS.len() as u32 - 1)));
    let folder = gtk::Entry::new();
    folder.set_text(&mem.get("folder").unwrap_or_else(|| home().join("Music").to_string_lossy().into_owned()));
    let choose = gtk::Button::with_label("Choose…");
    let pattern = gtk::Entry::new();
    let pattern_for = |o: u32| match fileops::OPS[o as usize].0 {
        Op::Rename => Remember(ui, "fileops").get("pattern_rename").unwrap_or_else(|| fileops::DEFAULT_RENAME.into()),
        _ => Remember(ui, "fileops").get("pattern").unwrap_or_else(|| fileops::DEFAULT_MOVE.into()),
    };
    pattern.set_text(&pattern_for(op.selected()));
    let prune = gtk::CheckButton::with_label("Remove empty source folders");
    prune.set_active(mem.get("prune").as_deref() != Some("0"));
    let preview = gtk::TextView::builder().editable(false).cursor_visible(false).monospace(true).wrap_mode(gtk::WrapMode::WordChar).build();
    let scroll = gtk::ScrolledWindow::builder().child(&preview).vexpand(true).hexpand(true).min_content_height(120).build();

    row(&g, 0, "Operation", &op);
    g.attach(&label("Destination folder"), 0, 1, 1, 1);
    folder.set_hexpand(true);
    g.attach(&folder, 1, 1, 1, 1);
    g.attach(&choose, 2, 1, 1, 1);
    row(&g, 2, "File name pattern", &pattern);
    g.attach(&prune, 1, 3, 2, 1);
    g.attach(&label("Preview"), 0, 4, 3, 1);
    g.attach(&scroll, 0, 5, 3, 1);
    let (bbox, cancel, go) = buttons("Run");
    g.attach(&bbox, 0, 6, 3, 1);
    win.set_child(Some(&g));

    let steps: Rc<RefCell<Vec<fileops::Step>>> = Rc::default();
    let refresh = {
        let (op, folder, choose, pattern, prune, preview, steps, items, go) =
            (op.clone(), folder.clone(), choose.clone(), pattern.clone(), prune.clone(), preview.clone(), steps.clone(), items.clone(), go.clone());
        Rc::new(move || {
            let o = fileops::OPS[op.selected() as usize].0;
            folder.set_sensitive(o != Op::Rename);
            choose.set_sensitive(o != Op::Rename);
            prune.set_sensitive(matches!(o, Op::Move | Op::Rename));
            let dest = PathBuf::from(folder.text().as_str());
            let plan = fileops::plan(&items, o, (o != Op::Rename).then_some(dest.as_path()), &pattern.text());
            let mut text = String::new();
            for s in &plan {
                match &s.dst {
                    Ok(d) => text.push_str(&format!("{}\n  → {}\n", s.src, d.display())),
                    Err(e) => text.push_str(&format!("{}\n  ✗ {e}\n", s.src)),
                }
            }
            go.set_sensitive(plan.iter().any(|s| s.dst.is_ok()));
            preview.buffer().set_text(&text);
            *steps.borrow_mut() = plan;
        })
    };
    {
        let (r, pattern) = (refresh.clone(), pattern.clone());
        let mem_patterns = (pattern_for(0), pattern_for(2));
        op.connect_selected_notify(move |d| {
            let o = fileops::OPS[d.selected() as usize].0;
            pattern.set_text(if o == Op::Rename { &mem_patterns.1 } else { &mem_patterns.0 });
            r();
        });
    }
    for e in [&folder, &pattern] {
        let r = refresh.clone();
        e.connect_changed(move |_| r());
    }
    refresh();
    {
        let (ui, w, f) = (ui.clone(), win.clone(), folder.clone());
        choose.connect_clicked(move |_| choose_folder(&ui, &w, &f));
    }
    {
        let w = win.clone();
        cancel.connect_clicked(move |_| w.close());
    }
    {
        let (ui, w) = (ui.clone(), win.clone());
        go.connect_clicked(move |b| {
            let o = fileops::OPS[op.selected() as usize].0;
            let mem = Remember(&ui, "fileops");
            mem.set("op", op.selected());
            mem.set(if o == Op::Rename { "pattern_rename" } else { "pattern" }, pattern.text());
            if o != Op::Rename {
                mem.set("folder", folder.text());
            }
            mem.set("prune", if prune.is_active() { 1 } else { 0 });
            b.set_sensitive(false);
            let todo: Vec<fileops::Step> = steps.borrow().iter().filter(|s| s.dst.is_ok()).cloned().collect();
            let prune = prune.is_active() && matches!(o, Op::Move | Op::Rename);
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                for s in todo {
                    let r = fileops::run(&s, o);
                    if r.is_ok() && prune {
                        fileops::remove_empty_folders(std::path::Path::new(&s.src));
                    }
                    let _ = tx.send((s.src.clone(), r));
                }
            });
            let (ui, w, preview) = (ui.clone(), w.clone(), preview.clone());
            let mut log = String::new();
            let mut failed = false;
            let (mut moved, mut shown_at) = (HashMap::<String, String>::new(), std::time::Instant::now());
            glib::timeout_add_local(Duration::from_millis(50), move || loop {
                let got = rx.try_recv();
                if !moved.is_empty() && (shown_at.elapsed() >= SHOW_EVERY || matches!(got, Err(std::sync::mpsc::TryRecvError::Disconnected))) {
                    ui.update_tracks(|t| moved.get(&t.path).map(|to| Track { path: to.clone(), ..t.clone() }));
                    moved.clear();
                    shown_at = std::time::Instant::now();
                }
                match got {
                    Ok((src, Ok((dst, note)))) => {
                        let dst = dst.to_string_lossy().into_owned();
                        if matches!(o, Op::Move | Op::Rename) {
                            let _ = ui.db.borrow().move_path(&src, &dst);
                            moved.insert(src, dst.clone());
                        }
                        match note {
                            // The file went, but not everything with it: left on screen to read.
                            Some(n) => {
                                failed = true;
                                log.push_str(&format!("✓ {dst}, but {n}\n"));
                            }
                            None => log.push_str(&format!("✓ {dst}\n")),
                        }
                    }
                    Ok((src, Err(e))) => {
                        failed = true;
                        log.push_str(&format!("✗ {src}: {e}\n"));
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        if failed {
                            preview.buffer().set_text(&log);
                        } else {
                            w.close();
                        }
                        return glib::ControlFlow::Break;
                    }
                }
            });
        });
    }
    win.present();
}

