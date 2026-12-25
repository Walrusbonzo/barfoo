//! Settings > Outputs > Test formats…: plays the formats in the user's music on the DLNA renderer to find
//! out which it supports (the work is in profile.rs). This shows the test that formattest.rs
//! runs, which the companion app can show and answer too.

use crate::formattest::{self, Stage};
use crate::profile::{Answer, Options, Verdict};
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

fn text(s: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(s));
    l.set_wrap(true);
    l.set_xalign(0.0);
    l
}

pub fn open(parent: &gtk::Window, device: crate::dlna::Device) {
    let win = gtk::Window::builder().title(format!("Test formats: {}", device.label())).transient_for(parent).modal(true).default_width(620).default_height(560).build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
        m(&root, 14);
    }
    root.append(&text(
        "barfoo finds every format in your playlists (or your library folders, if the playlists are empty), and plays part \
         of a random track in each on the renderer. Formats it can't play are then sent in the closest form that it can.",
    ));
    let warning = text("The music plays at the renderer's current volume: check it before you start.");
    warning.add_css_class("warning");
    root.append(&warning);
    let ask = gtk::CheckButton::with_label("Ask me what I hear (recommended)");
    ask.set_active(true);
    ask.set_tooltip_text(Some("Some renderers accept a format but play silence, or use the wrong speakers. Only a listener can tell."));
    let fresh = gtk::CheckButton::with_label("Test again what was tested before");
    let quick = gtk::CheckButton::with_label("Quick: test only the best version of each format");
    quick.set_active(true);
    quick.set_tooltip_text(Some("When a format plays, the same one at a lower rate or depth is taken to play too"));
    root.append(&ask);
    root.append(&quick);
    root.append(&fresh);
    let elsewhere = text("You can close this window and answer from the barfoo app on your phone: \u{22ee} > Test formats.");
    elsewhere.add_css_class("dim-label");
    root.append(&elsewhere);

    let bar = gtk::ProgressBar::new();
    bar.set_visible(false);
    root.append(&bar);
    let status = text("");
    status.set_selectable(true);
    root.append(&status);

    let question = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    question.set_visible(false);
    root.append(&question);

    let results = gtk::ListBox::new();
    results.set_selection_mode(gtk::SelectionMode::None);
    let scroll = gtk::ScrolledWindow::builder().child(&results).vexpand(true).has_frame(true).build();
    root.append(&scroll);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let close = gtk::Button::with_label("Close");
    let stop = gtk::Button::with_label("Stop");
    let start = gtk::Button::with_label("Start");
    start.add_css_class("suggested-action");
    buttons.append(&close);
    buttons.append(&stop);
    buttons.append(&start);
    root.append(&buttons);
    win.set_child(Some(&root));

    // The question on screen, which the answer buttons answer.
    let asked = Rc::new(Cell::new(0u64));
    for (label, answer) in [
        ("Sounds right", Answer::Plays),
        ("Silent", Answer::Silent),
        ("Noise or wrong speakers", Answer::Wrong),
        ("Play again", Answer::Again),
        ("Skip ahead", Answer::Ahead),
        ("Skip format", Answer::Skip),
    ] {
        let b = gtk::Button::with_label(label);
        if answer == Answer::Plays {
            b.add_css_class("suggested-action");
        }
        let (asked, row) = (asked.clone(), question.clone());
        b.connect_clicked(move |_| {
            row.set_visible(false);
            // Refused when the phone was quicker, which is fine.
            let _ = formattest::answer(asked.get(), answer);
        });
        question.append(&b);
    }
    stop.connect_clicked(|_| formattest::stop());
    {
        // A running test goes on without the window.
        let w = win.clone();
        close.connect_clicked(move |_| w.close());
    }

    // Show a test once it runs (an earlier one's end is old news), until the window goes.
    let following = Rc::new(Cell::new(formattest::running()));
    let shown = Rc::new(Cell::new(0usize));
    let show = {
        let (ask, quick, fresh, start, stop) = (ask.clone(), quick.clone(), fresh.clone(), start.clone(), stop.clone());
        let following = following.clone();
        move || {
            let v = formattest::view();
            let running = v.stage.running();
            following.set(following.get() || running);
            for c in [ask.upcast_ref::<gtk::Widget>(), quick.upcast_ref(), fresh.upcast_ref(), start.upcast_ref()] {
                c.set_sensitive(!running);
            }
            stop.set_visible(running);
            stop.set_sensitive(v.stage != Stage::Stopping);
            bar.set_visible(running);
            asked.set(v.question);
            question.set_visible(v.stage == Stage::Asking);
            if !following.get() {
                return;
            }
            match v.stage {
                Stage::Finding | Stage::Survey => bar.pulse(),
                _ => bar.set_fraction(v.n.saturating_sub(1) as f64 / v.total.max(1) as f64),
            }
            let now = match v.stage {
                Stage::Idle => String::new(),
                Stage::Finding => "Looking for the renderer…".into(),
                Stage::Survey if v.surveyed == 0 => "Looking through your music…".into(),
                Stage::Survey => format!("Looking through your music: {} tracks", v.surveyed),
                Stage::Playing | Stage::Asking => {
                    let of = if v.n == 0 { String::new() } else { format!(" ({} of {})", v.n, v.total) };
                    let note = if v.note.is_empty() { String::new() } else { format!("\n{}", v.note) };
                    format!("{}{of}\nSending {}\n{}{note}", v.label, v.sending, v.file)
                }
                Stage::Stopping => "Stopping…".into(),
                Stage::Ended => v.summary.clone(),
            };
            // Setting it again would undo a selection.
            if status.text() != now {
                status.set_text(&now);
            }
            if v.results.len() < shown.get() {
                while let Some(row) = results.first_child() {
                    results.remove(&row);
                }
                shown.set(0);
            }
            for (label, verdict) in &v.results[shown.get()..] {
                let found = match verdict {
                    Verdict::Plays => "plays",
                    Verdict::Silent => "silent",
                    Verdict::Wrong => "noise or wrong speakers",
                    Verdict::Refused => "not supported",
                };
                let row = text(&format!("{label}: {found}"));
                if *verdict != Verdict::Plays {
                    row.add_css_class("dim-label");
                }
                row.set_margin_start(8);
                results.prepend(&row);
            }
            shown.set(v.results.len());
        }
    };
    show();
    {
        let (show, following) = (show.clone(), following);
        start.connect_clicked(move |_| {
            let options = Options { device: Some(device.clone()), ask: ask.is_active(), fresh: fresh.is_active(), quick: quick.is_active() };
            // Refused only when one was started from the phone just now: that one is shown.
            let _ = formattest::start(options);
            following.set(true);
            show();
        });
    }
    win.present();
    let w = win.downgrade();
    glib::timeout_add_local(Duration::from_millis(150), move || match w.upgrade() {
        Some(w) if w.is_visible() => {
            show();
            glib::ControlFlow::Continue
        }
        _ => glib::ControlFlow::Break,
    });
}
