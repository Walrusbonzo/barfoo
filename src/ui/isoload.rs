//! ISO Track Loading: the window where the formats of SACD, DVD-Audio and Blu-ray discs are
//! put in priority order (see `isoformat`), for discs added to a playlist from then on.

use super::Ui;
use crate::isoformat::{self, Prefs};
use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::RefCell;
use std::rc::Rc;

/// One priority list: its formats in order, and the widget showing them.
struct Ranking {
    items: RefCell<Vec<String>>,
    view: gtk::ListBox,
}

impl Ranking {
    fn new(items: Vec<String>) -> Rc<Self> {
        let view = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::Single).build();
        let r = Rc::new(Ranking { items: RefCell::new(items), view });
        r.fill(None);
        // Press a row and let go over another to move it there; a press that barely moves
        // selects the row. The gesture takes every press on the list (a pointer drag within
        // the list rather than drag-and-drop, so it works on any display, and the list's own
        // click handling can't cancel it part-way).
        let drag = gtk::GestureDrag::new();
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        let from: Rc<std::cell::Cell<Option<(usize, f64)>>> = Rc::default();
        {
            let (me, from) = (Rc::downgrade(&r), from.clone());
            drag.connect_drag_begin(move |g, _, y| {
                let Some(me) = me.upgrade() else { return };
                let row = me.view.row_at_y(y as i32).filter(|_| !me.items.borrow().is_empty());
                from.set(row.map(|row| (row.index() as usize, y)));
                if from.get().is_some() {
                    g.set_state(gtk::EventSequenceState::Claimed);
                }
            });
        }
        {
            let me = Rc::downgrade(&r);
            drag.connect_drag_update(move |_, _, dy| {
                if dy.abs() > 6.0 {
                    if let Some(me) = me.upgrade() {
                        me.view.set_cursor_from_name(Some("grabbing"));
                    }
                }
            });
        }
        {
            let (me, from) = (Rc::downgrade(&r), from.clone());
            drag.connect_drag_end(move |_, _, dy| {
                let Some(me) = me.upgrade() else { return };
                me.view.set_cursor_from_name(None);
                let Some((start, y)) = from.take() else { return };
                if dy.abs() <= 6.0 {
                    if let Some(row) = me.view.row_at_index(start as i32) {
                        me.view.select_row(Some(&row));
                    }
                    return;
                }
                let n = me.items.borrow().len();
                // Above the first row or below the last: to the top or the bottom.
                let to = match me.view.row_at_y((y + dy) as i32) {
                    Some(row) => row.index() as usize,
                    None if dy < 0.0 => 0,
                    None => n.saturating_sub(1),
                };
                me.place(start, to);
            });
        }
        r.view.add_controller(drag);
        r
    }

    fn selected(&self) -> Option<usize> {
        self.view.selected_row().map(|row| row.index() as usize)
    }

    /// Show the list, the row at `select` selected.
    fn fill(self: &Rc<Self>, select: Option<usize>) {
        self.view.remove_all();
        let items = self.items.borrow().clone();
        if items.is_empty() {
            let l = gtk::Label::new(Some("No formats seen yet"));
            l.add_css_class("dim-label");
            l.set_margin_top(8);
            l.set_margin_bottom(8);
            self.view.append(&l);
            return;
        }
        for (i, label) in items.iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_margin_top(4);
            row.set_margin_bottom(4);
            row.set_margin_start(8);
            row.set_margin_end(8);
            let rank = gtk::Label::new(Some(&format!("{}.", i + 1)));
            rank.add_css_class("dim-label");
            rank.set_width_chars(3);
            rank.set_xalign(1.0);
            row.append(&rank);
            let name = gtk::Label::new(Some(label));
            name.set_xalign(0.0);
            name.set_hexpand(true);
            row.append(&name);
            // A plain grip (the drag-handle icon isn't in every icon theme).
            let grip = gtk::Label::new(Some("≡"));
            grip.add_css_class("dim-label");
            grip.set_tooltip_text(Some("Drag to reorder"));
            row.append(&grip);
            let lbr = gtk::ListBoxRow::builder().child(&row).build();
            self.view.append(&lbr);
        }
        if let Some(row) = select.and_then(|i| self.view.row_at_index(i as i32)) {
            self.view.select_row(Some(&row));
        }
    }

    /// Move the format at `from` to `to`.
    fn place(self: &Rc<Self>, from: usize, to: usize) {
        {
            let mut items = self.items.borrow_mut();
            if from >= items.len() || to >= items.len() || from == to {
                return;
            }
            let x = items.remove(from);
            items.insert(to, x);
        }
        self.fill(Some(to));
    }

    fn step(self: &Rc<Self>, up: bool) {
        let Some(i) = self.selected() else { return };
        let n = self.items.borrow().len();
        let to = if up { i.checked_sub(1) } else { (i + 1 < n).then_some(i + 1) };
        if let Some(to) = to {
            self.place(i, to);
        }
    }

    /// The list with its title, and up/down buttons beside it.
    fn panel(self: &Rc<Self>, title: &str) -> gtk::Box {
        let col = gtk::Box::new(gtk::Orientation::Vertical, 6);
        col.set_hexpand(true);
        let head = gtk::Label::new(Some(title));
        head.set_xalign(0.0);
        head.add_css_class("heading");
        col.append(&head);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let scroll = gtk::ScrolledWindow::builder().child(&self.view).vexpand(true).hexpand(true).min_content_height(260).build();
        scroll.add_css_class("frame");
        row.append(&scroll);
        let buttons = gtk::Box::new(gtk::Orientation::Vertical, 6);
        buttons.set_valign(gtk::Align::Center);
        for (icon, tip, up) in [("go-up-symbolic", "Move up (higher priority)", true), ("go-down-symbolic", "Move down (lower priority)", false)] {
            let b = gtk::Button::from_icon_name(icon);
            b.set_tooltip_text(Some(tip));
            let me = self.clone();
            b.connect_clicked(move |_| me.step(up));
            buttons.append(&b);
        }
        row.append(&buttons);
        col.append(&row);
        col
    }
}

pub fn open(ui: &Rc<Ui>) {
    let p = isoformat::prefs();
    let known = isoformat::known();
    let multi = Ranking::new(isoformat::ordered(&p.multi, &known, true));
    let stereo = Ranking::new(isoformat::ordered(&p.stereo, &known, false));

    let win = gtk::Window::builder().title("ISO Track Loading").transient_for(&ui.win).modal(true).default_width(900).default_height(560).build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    for m in [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end] {
        m(&root, 14);
    }
    let about = gtk::Label::new(Some(
        "Which version of an SACD, DVD-Audio or Blu-ray disc is loaded when it is added to a playlist: the format \
         highest in the list that the disc has. Discs already in a playlist stay as they are. Drag a format, or \
         select it and use the arrows, to change the order.",
    ));
    about.set_wrap(true);
    about.set_xalign(0.0);
    about.set_max_width_chars(110);
    root.append(&about);
    let all = gtk::CheckButton::with_label("Load all tracks");
    all.set_active(p.all);
    all.set_tooltip_text(Some("Ticked: a disc added to a playlist lists every version on it (every SACD area, DVD-Audio title and Blu-ray audio stream), and the lists below are not used."));
    root.append(&all);
    let both = gtk::CheckButton::with_label("Multi-channel and Stereo?");
    both.set_active(p.both);
    both.set_tooltip_text(Some(
        "Ticked: load the top multi-channel format and the top stereo format. Unticked: only the top multi-channel \
         format (a disc with no multi-channel version still gets its stereo one).",
    ));
    root.append(&both);
    let lists = gtk::Box::new(gtk::Orientation::Horizontal, 18);
    lists.set_homogeneous(true);
    lists.set_vexpand(true);
    lists.append(&multi.panel("Multi-channel"));
    let stereo_panel = stereo.panel("Stereo");
    stereo_panel.set_visible(p.both);
    lists.append(&stereo_panel);
    root.append(&lists);
    {
        let sp = stereo_panel.clone();
        both.connect_toggled(move |b| sp.set_visible(b.is_active()));
    }
    // With every version loaded the choices below don't apply: shown greyed out.
    let follow = {
        let (both, lists) = (both.clone(), lists.clone());
        move |on: bool| {
            both.set_sensitive(!on);
            lists.set_sensitive(!on);
        }
    };
    follow(p.all);
    all.connect_toggled(move |a| follow(a.is_active()));
    let bbox = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bbox.set_halign(gtk::Align::End);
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
            let p = Prefs { all: all.is_active(), both: both.is_active(), multi: multi.items.borrow().clone(), stereo: stereo.items.borrow().clone() };
            let db = ui.db.borrow();
            db.set_setting(isoformat::KEY_ALL, if p.all { "1" } else { "0" });
            db.set_setting(isoformat::KEY_BOTH, if p.both { "1" } else { "0" });
            db.set_setting(isoformat::KEY_MULTI, &p.multi.join("\n"));
            db.set_setting(isoformat::KEY_STEREO, &p.stereo.join("\n"));
            isoformat::set_prefs(p);
            w.close();
        });
    }
    win.present();
}
