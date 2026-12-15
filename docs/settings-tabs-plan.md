# Settings window: two tabs, and ISO Track Loading out of the context menu

Date: 2026-12-15 · Grounding: src/ui/settings.rs (278 lines), src/ui/isoload.rs (249 lines),
src/isoformat.rs (431 lines), src/ui.rs (2152 lines).

## Current state

**Settings window** (`src/ui/settings.rs`) — opened from the Configuration submenu via
`app.settings` → `settings::open(ui)`. A plain vertical `gtk::Box` in a 640×600 window, one
heading + note + control per setting (library folders, HDMI device, DLNA renderer), and a
Cancel / **Save** pair at the bottom: Save writes the config file (`config::save`,
settings.rs:269) and closes.

**ISO Track Loading window** (`src/ui/isoload.rs`) — opened from the same Configuration submenu
via `app.iso-loading` → `isoload::open(ui)`. A 900×560 modal window with:
- an about label explaining what the priority lists do (isoload.rs:180–188),
- two check buttons — **Load all tracks** (`p.all`) and **Multi-channel and Stereo?** (`p.both`),
- two side-by-side `Ranking` panels (Multi-channel, Stereo), each a `gtk::ListBox` of draggable
  rows with up/down arrows and a `≡` grip,
- a Cancel / Save footer.

Save writes the four rows to the SQLite settings table (`isoformat::KEY_*`, isoload.rs:240–244):
`all`, `both`, and the two comma-separated priority orders; then
`isoformat::set_prefs(p)`.

**Storage** — the two windows save to *different* places: the settings window writes the config
file (`config::save`, settings.rs:269), the ISO window writes the SQLite settings table
(isoload.rs:240–244). Both windows are transient on `ui.win`, so closing Settings does not
close the ISO window.

**Entry points** — both actions are registered in the action table (ui.rs:1951–1952):

```
action("iso-loading", &[], … isoload::open(ui));
action("settings",   &[], … settings::open(ui));
```

and both are reached through one shared two-item `gio::Menu` helper, `config_menu()`
(ui.rs:1571–1576):

```
Settings…            → app.settings
ISO Track Loading…   → app.iso-loading
```

`config_menu()` is appended as a **Configuration** submenu in exactly two places: the playlist
right-click menu (ui.rs:1606) and the logs right-click menu (ui.rs:838). `mod isoload` and
`mod settings` are declared inside `src/ui.rs` (lines 24–25), which is itself
`#[cfg(feature = "gui")]` — no main.rs gate is involved.

## Target state

The Settings window becomes a `gtk::Notebook` with two tabs:

| Tab | Label | Content |
|---|---|---|
| 1 | **Settings** | Everything currently in settings.rs, unchanged. |
| 2 | **ISO Track Loading** | The isoload window's content, minus its own window chrome and Cancel. |

**ISO Track Loading leaves the right-click context menu** — the item is removed from
`config_menu()`, which drops it from both the playlist and logs menus at once, and the
`app.iso-loading` action registration goes with it. The **menu keeps its Configuration
label** (it is now a one-item submenu, "Settings…"); it is not flattened into a top-level
"Settings…" row, so the two existing call sites need no edit.

## Plan

### 1. `src/ui/settings.rs` — wrap in a Notebook

- Build a `gtk::Notebook::new()` and `append_page` twice.
- **Page 1** ("Settings"): the existing `root` content minus the Cancel/Save `bbox` (settings.rs:246–254) —
  the headings, notes and the library list. The **Save** button moves out of the per-page content
  into a shared footer *below* the notebook, so one button saves both tabs; Cancel stays beside
  it.
- **Page 2** ("ISO Track Loading"): `isoload::tab(ui)` — the new entry point from step 2.
- Widen the window: the ISO tab needs room for two side-by-side lists. `default_width(640)` →
  `default_width(960)`; the 600 height stays. Tab 1's rows are left-aligned and `hexpand`, so
  they absorb the extra width fine.
- The new structure:

```
win
 └ root (vertical)
    ├ notebook (vexpand)
    │  ├ page 0 "Settings": the settings rows (existing content)
    │  └ page 1 "ISO Track Loading": isoload::tab(ui)
    └ footer: [Cancel] [Save]  (suggested-action, right-aligned)
```

### 2. `src/ui/isoload.rs` — `open()` becomes `tab()`

- Replace `pub fn open(ui: &Rc<Ui>)` (the window builder, lines 169–249) with
  `pub fn tab(ui: &Rc<Ui>) -> gtk::Box` that returns the content box only:
  - keep: the about label (isoload.rs:180–188), the two `CheckButton`s, the `lists` box with both
    `Ranking` panels, the `both`→stereo-panel visibility wiring, and the `all`→grey-out wiring
    (isoload.rs:208–221).
  - drop: the `gtk::Window` builder, `transient_for`, `modal`, `present`, the Cancel/Save
    `bbox` (isoload.rs:222–229), and the `win.set_child` call.
  - the about label's `set_max_width_chars(110)` can stay; the tab is wider than the old window.
- The `Ranking` struct and its impl are untouched — they are already self-contained.
- **Save wiring moves to settings.rs.** The tab returns its widgets (or a small struct holding
  `all`, `both`, `multi`, `stereo`) so the settings window's single Save button can read them.
  Simplest: `tab()` returns `(gtk::Box, TabState)` where `TabState` holds the two `CheckButton`
  clones and the two `Rc<Ranking>`; settings.rs's save handler reads `TabState` and writes the
  four `db.set_setting` rows + `isoformat::set_prefs` exactly as the old isoload save did
  (isoload.rs:240–244), then falls through to the existing `config::save`.
- If `TabState` is awkward, an alternative is a `pub fn collect(state) -> Prefs` helper in
  isoload.rs. Either way the four KEY_* constants and the `join("\n")` encoding are unchanged.

### 3. `src/ui.rs` — remove the context-menu item

- **`config_menu()`** (ui.rs:1571–1576): delete the line
  `m.append(Some("ISO Track Loading…"), Some("app.iso-loading"));` (ui.rs:1574). The submenu is
  now one item ("Settings…"). Both call sites (ui.rs:838 logs menu, ui.rs:1606 playlist menu)
  pick this up automatically — no other edit needed for the menus.
- **Action registration** (ui.rs:1951): delete
  `action("iso-loading", &[], Box::new(|ui| isoload::open(ui)));`.
- **`mod isoload;`** (ui.rs:24): keep it — the module still provides `tab()`. No main.rs gate is
  needed: `mod isoload`/`mod settings` live *inside* `src/ui.rs`, and `mod ui` is already
  `#[cfg(feature = "gui")]` (main.rs:33–34), so the whole subtree is GUI-only in both build
  shapes today.

### 4. Save button behaviour (settings.rs)

The single **Save** button now does, in order:

1. Read the settings rows (existing).
2. If the ISO tab's state is readable, write the four `db.set_setting` rows and
   `isoformat::set_prefs(p)`.
3. `config::save` (existing) — writes the config file.
4. Close the window.

Both tabs save together; there is no per-tab save. This matches the user's mental model: one
window, one Save.

### 5. Migration / no data change

- The four KEY_* settings and their encoding are untouched — existing saved prefs load as-is.
- `isoformat::load()` at main.rs:58 is untouched.
- No config-file format change.

## Files touched

| File | Change |
|---|---|
| `src/ui/settings.rs` | Notebook wrapper, two pages, shared Save footer, widened window, ISO save in the handler. |
| `src/ui/isoload.rs` | `open()` → `tab()` returning `(gtk::Box, TabState)`; drop window/Cancel/Save. |
| `src/ui.rs` | Remove the ISO item from `config_menu()`; remove the `app.iso-loading` action. |

## Verification

- `cargo check` and `cargo check --all-targets` clean.
- Run the GUI: right-click the playlist → Configuration shows only **Settings…**.
- Open Settings → two tabs; tab 1 has the existing rows, tab 2 has the ISO rankings.
- Reorder a format on tab 2, hit Save, reopen — order persists (written to the SQLite table).
- Change a library folder on tab 1, hit Save, reopen — persists (written to the config file).
- Toggle **Load all tracks** on tab 2 → the stereo panel greys out (existing wiring).

## Risk / notes

- **Two save destinations, one button** is the only behavioural merge. The SQLite writes and the
  config-file write are independent; a failure in one should not block the other (match the
  existing `db.set_setting` error handling — it is `let db = ui.db.borrow()` and already tolerant).
- **Window width**: tab 1 was 640 wide; at 960 the rows still render (they are `hexpand`). If the
  author prefers tab 1 to stay compact, the Notebook could keep the window at 640 and let tab 2
  scroll horizontally — but widening is simpler and the ISO lists need it.
- **`TabState` lifetime**: it holds `Rc<Ranking>` and `gtk::CheckButton` clones; both outlive the
  window (the window is transient and the Rc's are kept alive by the widget tree). No dangling.