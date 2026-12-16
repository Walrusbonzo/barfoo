//! Decode problems in the window: a warning button in the status bar while there are new
//! ones, and the Settings tab with the log (decode-errors.log, beside the playlist database).

use gtk::prelude::*;
use gtk4 as gtk;

/// The status-bar button: hidden until a problem comes in.
pub struct Indicator {
    pub button: gtk::Button,
    label: gtk::Label,
    count: std::cell::Cell<usize>,
}

impl Indicator {
    pub fn new() -> Self {
        let label = gtk::Label::new(None);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_max_width_chars(70);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
        row.append(&label);
        let button = gtk::Button::builder().child(&row).has_frame(false).visible(false).action_name("app.decode-log").build();
        Indicator { button, label, count: std::cell::Cell::new(0) }
    }

    /// Show problems that just came in.
    pub fn add(&self, new: &[crate::errlog::Problem]) {
        let Some(last) = new.last() else { return };
        let n = self.count.get() + new.len();
        self.count.set(n);
        let name = std::path::Path::new(last.source.split(" · ").next().unwrap_or(&last.source))
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        let track = last.source.split_once(" · ").map(|(_, t)| format!(" {t}")).unwrap_or_default();
        self.label.set_text(&format!("{n} decode problem{}: {name}{track}: {}", if n == 1 { "" } else { "s" }, last.what));
        self.button.set_tooltip_text(Some(&format!("{}\n{}\n\nClick to see the log.", last.source, last.what)));
        self.button.set_visible(true);
    }

    /// The log is on show: hide the button until the next problem.
    pub fn seen(&self) {
        self.count.set(0);
        self.button.set_visible(false);
    }
}

/// The log, as a tab of the Settings window.
#[derive(Clone)]
pub struct Tab {
    pub root: gtk::Box,
    view: gtk::TextView,
}

impl Tab {
    pub fn new(win: &gtk::Window) -> Self {
        let root = super::settings::page(8);
        let where_ = gtk::Label::new(Some(&format!("Logged in {}", crate::errlog::log_path().display())));
        where_.set_xalign(0.0);
        where_.set_selectable(true);
        where_.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        where_.add_css_class("dim-label");
        root.append(&where_);
        let view = gtk::TextView::builder().editable(false).cursor_visible(false).monospace(true).wrap_mode(gtk::WrapMode::WordChar).build();
        let scroll = gtk::ScrolledWindow::builder().child(&view).vexpand(true).hexpand(true).build();
        scroll.add_css_class("frame");
        root.append(&scroll);
        let clear = gtk::Button::with_label("Clear log…");
        clear.set_halign(gtk::Align::Start);
        root.append(&clear);
        let tab = Tab { root, view };
        let (me, w) = (tab.clone(), win.clone());
        clear.connect_clicked(move |_| me.clear(&w));
        tab
    }

    /// Show the log as it is now.
    pub fn fill(&self) {
        let text = crate::errlog::read_log();
        let text = if text.is_empty() { "No decode problems logged.".to_string() } else { text };
        let buf = self.view.buffer();
        buf.set_text(&text);
        // Newest at the bottom: show it. (By a mark, which waits for the text to be laid out.)
        let end = buf.create_mark(None, &buf.end_iter(), false);
        self.view.scroll_to_mark(&end, 0.0, false, 0.0, 1.0);
    }

    fn clear(&self, win: &gtk::Window) {
        let d = gtk::AlertDialog::builder()
            .message("Clear the decode problem log?")
            .detail("Everything logged so far is deleted.")
            .buttons(["Cancel", "Clear log"])
            .cancel_button(0)
            .default_button(1)
            .modal(true)
            .build();
        let (me, w) = (self.clone(), win.clone());
        d.choose(Some(win), gtk::gio::Cancellable::NONE, move |r| {
            if r == Ok(1) {
                if let Err(e) = crate::errlog::clear_log() {
                    gtk::AlertDialog::builder().message("The log could not be cleared").detail(e.to_string()).modal(true).build().show(Some(&w));
                }
                me.fill();
            }
        });
    }
}
