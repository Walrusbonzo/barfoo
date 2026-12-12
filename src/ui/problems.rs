//! Decode problems in the window: a warning button in the status bar while there are new
//! ones, and a window with the log (decode-errors.log, beside the playlist database).

use super::Ui;
use gtk::prelude::*;
use gtk4 as gtk;
use std::rc::Rc;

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

    fn seen(&self) {
        self.count.set(0);
        self.button.set_visible(false);
    }
}

/// The log window (app.decode-log).
pub fn open(ui: &Rc<Ui>) {
    ui.problems.seen();
    let path = crate::errlog::log_path();
    let win = gtk::Window::builder()
        .title("Decode problems")
        .transient_for(&ui.win)
        .modal(true)
        .default_width(900)
        .default_height(520)
        .build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
        m(&root, 14);
    }
    let where_ = gtk::Label::new(Some(&format!("Logged in {}", path.display())));
    where_.set_xalign(0.0);
    where_.set_selectable(true);
    where_.add_css_class("dim-label");
    root.append(&where_);
    let view = gtk::TextView::builder().editable(false).cursor_visible(false).monospace(true).wrap_mode(gtk::WrapMode::WordChar).build();
    let scroll = gtk::ScrolledWindow::builder().child(&view).vexpand(true).hexpand(true).build();
    scroll.add_css_class("frame");
    root.append(&scroll);
    let fill = {
        let view = view.clone();
        move || {
            let text = crate::errlog::read_log();
            let text = if text.is_empty() { "No decode problems logged.".to_string() } else { text };
            let buf = view.buffer();
            buf.set_text(&text);
            // Newest at the bottom: show it.
            let mut end = buf.end_iter();
            view.scroll_to_iter(&mut end, 0.0, false, 0.0, 1.0);
        }
    };
    fill();
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let clear = gtk::Button::with_label("Clear log");
    let close = gtk::Button::with_label("Close");
    close.add_css_class("suggested-action");
    buttons.append(&clear);
    buttons.append(&close);
    root.append(&buttons);
    win.set_child(Some(&root));
    {
        let w = win.clone();
        close.connect_clicked(move |_| w.close());
    }
    {
        let w = win.clone();
        clear.connect_clicked(move |_| {
            let d = gtk::AlertDialog::builder()
                .message("Clear the decode problem log?")
                .detail("Everything logged so far is deleted.")
                .buttons(["Cancel", "Clear log"])
                .cancel_button(0)
                .default_button(1)
                .modal(true)
                .build();
            let fill = fill.clone();
            let w2 = w.clone();
            d.choose(Some(&w), gtk::gio::Cancellable::NONE, move |r| {
                if r == Ok(1) {
                    if let Err(e) = crate::errlog::clear_log() {
                        gtk::AlertDialog::builder().message("The log could not be cleared").detail(e.to_string()).modal(true).build().show(Some(&w2));
                    }
                    fill();
                }
            });
        });
    }
    win.present();
}
