# Dead code audit and removal plan

Date: 2026-12-15 · Toolchain: cargo 1.100.1 (Arch) · Toolchain note: rustc is Arch's, no rustup, only `x86_64-unknown-linux-gnu` installed.

## Method

Three `cargo check` passes, because the crate has two feature configurations (GTK GUI default,
`--no-default-features` daemon-only) and a dead-code verdict only holds if it holds for both:

| Pass | Command | Warnings before |
|---|---|---|
| GUI binary | `cargo check` | 0 |
| GUI all targets | `cargo check --all-targets` | 0 |
| Daemon | `cargo check --no-default-features` | **48** |

Everything flagged in the daemon pass was then traced: each item was grepped for callers outside
its own module, and transitive chains resolved (an item with no direct caller may still be reached
through another flagged item).

## Finding: no dead code — 48 feature-gating false positives

- The GUI build is warning-clean, so every flagged item is *alive* in the GUI configuration.
- Every flagged item has a consumer in a GUI-only file (`ui.rs`, `ui/dialogs.rs`, `ui/actions.rs`,
  `ui/artview.rs`, `ui/isoload.rs`, `lookup.rs`, `search.rs`) or is reached transitively:
  - `columns::number`/`columns::text` ← `compare` (sort.rs:114, the `Key::Column` arm)
  - `size_text` ← `text` (columns.rs:109)
  - `to_text` ← `save` (config.rs:122, 222, 223)
  - `Cmd::Quit` ← `Player::quit` (engine.rs:227, 595, 929)
  - sort internals (`track_number`, `disc_number`, `disc_part`, `album_order`, `natural`) ←
    `compare` / `shuffle` (sort.rs:88–120)
- The `db.rs:152` "multiple methods are never used" items are private helpers; all 17 `pub fn` in
  db.rs have callers outside db.rs.

So the plan is not deletion but **telling the daemon build that GUI-only code is expected**, which
is exactly the convention the codebase already established:

- `isoformat.rs:8`, `errlog.rs:4`, `mp3fix.rs:14` — module-level
  `#![cfg_attr(not(feature = "gui"), allow(dead_code))]`
- `dst.rs:705`, `dst.rs:711` — `#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]` on the
  AVX2 tier (all legitimate; left alone)

## Inventory (48 warnings → 56 named items)

| Module | Items | GUI consumer |
|---|---|---|
| `columns.rs` (10) | `Column`, `col`, `ALL`, `DEFAULT`, `album_artist`, `track_artist`, `size_text`, `text`, `number`, `by_id` | ui.rs, ui/artview.rs, ui/isoload.rs; `number`/`text` ← sort.rs:114 |
| `config.rs` (2) | `to_text`, `save` | Settings window |
| `convert.rs` (5) | `qualities`, `lossy`, `RATES`, `BITS`, fields `0`/`1` | Convert dialog |
| `db.rs` (3) | `move_path`, `update_meta`, `update_meta_many` | dialogs.rs, ui.rs |
| `dlna.rs` (1) | `names` | Renderer picker |
| `engine.rs` (9) | `Cmd::Quit`, `Cmd::Current`, `Gain::label`, `Out::at/index/label`, `Event::Output` field `0`, `Player::quit` | ui.rs |
| `fileops.rs` (8) | `Op`, `OPS`, `DEFAULT_MOVE`, `DEFAULT_RENAME`, `Step`, `plan`, `run`, `remove_empty_folders` | ui.rs, dialogs.rs, actions.rs |
| `rg.rs` (4) | `Mode`, `album_key`, `Progress`, `spawn` | Scan/analyze actions |
| `sort.rs` (9) | `Key`, `natural`, `track_number`, `album_artist`, `disc_number`, `disc_part`, `album_order`, `compare`, `shuffle` | ui.rs, search.rs, actions.rs, lookup.rs |
| `tags.rs` (5) | `STANDARD`, `taggable`, `writable`, `Keep`/`Clear` variants | ui.rs, dialogs.rs, actions.rs, lookup.rs |

## Changes applied

**Ten modules** get the module-level allow attribute after the doc block, matching
isoformat/errlog/mp3fix:

```rust
#![cfg_attr(not(feature = "gui"), allow(dead_code))]
```

- `columns.rs`, `config.rs`, `convert.rs`, `db.rs`, `dlna.rs`, `engine.rs`, `fileops.rs`, `rg.rs`,
  `sort.rs`, `tags.rs`

- `columns.rs` was first cfg-gated at its declaration in main.rs (`#[cfg(feature = "gui")] mod
  columns;`), on the assumption that it was 100% GUI-only. It isn't: `sort::compare`'s `Key::Column`
  arm calls `columns::number`/`columns::text` (sort.rs:114) and sort.rs is daemon-used, so the gate
  broke the daemon build with E0433. The allow attribute is the granularity that works.
- The other nine are each *partially* shared with the daemon (`sort::albums_split_by_format` and
  `fileops::move_and_rename` are daemon-used; the rest have daemon-side entry points), so a module
  cfg-gate would not compile — the allow attribute is the correct granularity.

Net diff: 10 files, +10 lines, −0.

## Verification

```
cargo check                          → 0 warnings
cargo check --all-targets            → 0 warnings
cargo check --no-default-features    → 0 warnings
```

## What was ruled out (no action)

- **Cargo dependencies**: all 12 (ffmpeg_next, alsa, rusqlite, gtk4, walkdir, anyhow, libc, md5,
  serde_json, mdns_sd, lofty, roxmltree) have ≥1 referencing source file.
- **Android app**: every Kotlin function with ≤1 reference is a framework callback (NsdManager
  listener, Service lifecycle); `ic_walrus` is referenced by `mipmap-anydpi-v26/ic_launcher.xml:4`.
- **dst.rs Tier/AVX2 consts**: target_arch-gated, legitimate.

## Optional follow-ups

1. **Regression guard** — add `cargo check --no-default-features` to the release workflow so a
   future GUI-only addition that breaks the daemon build is caught at check time, not by a
   user running the daemon.
2. **aarch64 pass** — needs `rustup target add aarch64-unknown-linux-gnu` (not installed);
   expected to behave like the daemon pass (only the two dst.rs items are target-gated).
3. **Semantic audit** — the compiler finds *unused* code, not *unreachable* code; e.g. a
   `#[cfg]`-gated mod that compiles but is never called at runtime would need manual tracing.