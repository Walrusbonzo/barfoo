//! Settings > Test formats: plays the formats in the user's music on the DLNA renderer to find
//! out which it supports (the work is in profile.rs).

use crate::profile::{self, Answer, Options, Step, Verdict};
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{channel, Sender, TryRecvError};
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
        "barfoo finds every format in your playlists and library folders, and plays part of a random track in each on the \
         renderer. Formats it can't play are then sent in the closest form that it can.",
    ));
    let warning = text("The music plays at the renderer's current volume: check it before you start.");
    warning.add_css_class("warning");
    root.append(&warning);
    let ask = gtk::CheckButton::with_label("Ask me what I hear (recommended)");
    ask.set_active(true);
    ask.set_tooltip_text(Some("Some renderers accept a format but play silence, or use the wrong speakers. Only a listener can tell."));
    let fresh = gtk::CheckButton::with_label("Test again what was tested before");
    root.append(&ask);
    root.append(&fresh);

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
    let start = gtk::Button::with_label("Start");
    start.add_css_class("suggested-action");
    buttons.append(&close);
    buttons.append(&start);
    root.append(&buttons);
    win.set_child(Some(&root));

    // Answers go to the running test; dropping the sender stops it.
    let answers: Rc<RefCell<Option<Sender<Answer>>>> = Rc::default();
    for (label, answer) in [
        ("Sounds right", Answer::Plays),
        ("Silent", Answer::Silent),
        ("Noise or wrong speakers", Answer::Wrong),
        ("Play again", Answer::Again),
        ("Skip", Answer::Skip),
    ] {
        let b = gtk::Button::with_label(label);
        if answer == Answer::Plays {
            b.add_css_class("suggested-action");
        }
        let (answers, row) = (answers.clone(), question.clone());
        b.connect_clicked(move |_| {
            row.set_visible(false);
            if let Some(tx) = answers.borrow().as_ref() {
                let _ = tx.send(answer);
            }
        });
        question.append(&b);
    }
    {
        // While a test runs this is Stop; the window stays to show what was found.
        let (w, answers, status, question) = (win.clone(), answers.clone(), status.clone(), question.clone());
        close.connect_clicked(move |_| {
            // Cloned: closing the window takes the sender out.
            let running = answers.borrow().clone();
            match running {
                Some(tx) => {
                    let _ = tx.send(Answer::Stop);
                    question.set_visible(false);
                    status.set_text("Stopping…");
                }
                None => w.close(),
            }
        });
    }
    {
        let answers = answers.clone();
        win.connect_close_request(move |_| {
            answers.borrow_mut().take();
            glib::Propagation::Proceed
        });
    }

    let w = win.clone();
    start.connect_clicked(move |start| {
        let options = Options { device: Some(device.clone()), ask: ask.is_active(), fresh: fresh.is_active() };
        let (tx, steps) = channel();
        let (answer, waiting) = channel();
        answers.replace(Some(answer));
        std::thread::spawn(move || profile::run(options, tx, waiting));
        for c in [ask.upcast_ref::<gtk::Widget>(), fresh.upcast_ref(), start.upcast_ref()] {
            c.set_sensitive(false);
        }
        close.set_label("Stop");
        while let Some(row) = results.first_child() {
            results.remove(&row);
        }
        bar.set_fraction(0.0);
        bar.set_visible(true);
        status.set_text("Looking for the renderer…");
        let (w, ask, fresh, start, close) = (w.clone(), ask.clone(), fresh.clone(), start.clone(), close.clone());
        let (bar, status, question, results, answers) = (bar.clone(), status.clone(), question.clone(), results.clone(), answers.clone());
        let mut total = 0;
        glib::timeout_add_local(Duration::from_millis(100), move || {
            loop {
                let step = match steps.try_recv() {
                    Ok(s) => s,
                    Err(TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(TryRecvError::Disconnected) => Step::Failed("the test stopped unexpectedly".into()),
                };
                let end = match step {
                    Step::Survey(n) => {
                        bar.pulse();
                        status.set_text(&format!("Looking through your music: {n} tracks"));
                        None
                    }
                    Step::Start(name, n) => {
                        total = n;
                        status.set_text(&format!("{n} formats to try on {name}"));
                        None
                    }
                    Step::Testing { n, label, sending, track } => {
                        bar.set_fraction(n.saturating_sub(1) as f64 / total.max(1) as f64);
                        let file = std::path::Path::new(&track).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or(track);
                        let of = if n == 0 { String::new() } else { format!(" ({n} of {total})") };
                        status.set_text(&format!("{label}{of}\nSending {sending}\n{file}"));
                        None
                    }
                    Step::Ask => {
                        question.set_visible(true);
                        None
                    }
                    Step::Result(label, found) => {
                        let verdict = match found.verdict {
                            Verdict::Plays => "plays",
                            Verdict::Silent => "silent",
                            Verdict::Wrong => "noise or wrong speakers",
                            Verdict::Refused => "not supported",
                        };
                        let row = text(&format!("{label}: {verdict}"));
                        if found.verdict != Verdict::Plays {
                            row.add_css_class("dim-label");
                        }
                        row.set_margin_start(8);
                        results.prepend(&row);
                        None
                    }
                    Step::Done(s) | Step::Failed(s) => Some(s),
                };
                if let Some(s) = end {
                    status.set_text(&s);
                    bar.set_visible(false);
                    question.set_visible(false);
                    answers.borrow_mut().take();
                    for c in [ask.upcast_ref::<gtk::Widget>(), fresh.upcast_ref(), start.upcast_ref()] {
                        c.set_sensitive(true);
                    }
                    close.set_label("Close");
                    return glib::ControlFlow::Break;
                }
                if !w.is_visible() {
                    return glib::ControlFlow::Break;
                }
            }
        });
    });
    win.present();
}
