# Windows port: plan

Date: 2026-12-15 · Grounding: Cargo.toml, src/output.rs, src/spdif.rs, src/engine.rs,
src/httpd.rs, src/bluray.rs, src/config.rs, the seven `libc::` call sites, and the external-tool
subprocess list.

## Goal

A `barfoo.exe` that plays the same library bit-perfectly on Windows, with the same two build
shapes as today: the full GTK app, and a daemon-only binary (`--no-default-features`) that the
Android companion app talks to over HTTP.

## What the code already is, portability-wise

The codebase is unusually portable already. The audit found exactly **seven** `libc::` uses
across five files, **one** ALSA-dependent module, **zero** `cfg(unix)`/`std::os::unix` hits,
and **no** signal or fork handling:

| Site | Use | Windows answer |
|---|---|---|
| `src/fileops.rs:97` | `libc::EXDEV` (cross-device rename) | `raw_os_error()` is already the Win32 code: compare with 17 (`ERROR_NOT_SAME_DEVICE`) under `cfg(windows)` |
| `src/bluray.rs:196` | `libc::free` (libbluray FFI) | `CoTaskMemFree` / the DLL's own free, per libbluray's Windows convention |
| `src/bluray.rs:393` | `libc::SEEK_SET` (avio_seek) | Same constant, or `0` |
| `src/decode.rs:555,877` | `libc::EAGAIN` | `ERROR_NO_MORE_ITEMS` / `ErrorKind::WouldBlock` |
| `src/errlog.rs:29-31` | `libc::time` + `libc::localtime_r` | `libc::time` exists on MSVC too; only `localtime_r` differs — `localtime_s` (MSVC) or a small UTC fallback |

Everything else — decode, tags, scan, SACD/DVD-A/Blu-ray ISO parsing, DST, ReplayGain, SQLite,
the hand-rolled `httpd.rs` (`TcpListener`/`TcpStream`), `mdns-sd`, `lofty`, `roxmltree` — is
already cross-platform. The real work is the **audio output backend**, **FFmpeg**, **GTK**, and
**packaging the external tools**.

## The four hard problems

### 1. Audio output — ALSA → WASAPI / WDM-KS  (the big one)

`src/output.rs` (277 lines) is the *only* file in `src/` that references ALSA — verified by
grep. Its public surface, consumed by `engine.rs:6,205,246,854` and `main.rs:237,374`:

```
pub struct AlsaOut { … }
pub fn passthrough_codecs(device: &str) -> Vec<String>
pub struct HdmiPort { … }
pub fn hdmi_ports() -> Vec<HdmiPort>
pub fn auto_device() -> Option<String>
```

Plus `src/spdif.rs` (`Spdif::try_open`) which builds the **IEC 61937** bursts for HDMI
passthrough — that packing code is pure byte manipulation and ports unchanged; only the *device
open* around it is ALSA.

**Strategy — a backend seam, not a rewrite.** Introduce the output backend behind the existing
names so engine.rs keeps compiling:

- Extract a `backend` module with the five functions above as the contract.
- `backend::alsa` = today's `output.rs` (Linux).
- `backend::windows` = new, WASAPI-based.
- `engine.rs` calls `backend::{passthrough_codecs, hdmi_ports, auto_device, AlsaOut}` via a
  thin `pub use` that picks the implementation by `cfg`. (Or rename `AlsaOut` → `Output` and
  keep `AlsaOut` as a type alias on Linux to minimise churn.)

**Windows backend, in priority order:**

1. **WDM-KS (kernel streaming)** — the closest analogue to ALSA `hw:`: exclusive,
   bit-perfect, no resampler, supports IEC 61937 passthrough the same way. This is what a
   bit-perfect player wants and matches the ALSA exclusive-mode design.
2. **WASAPI exclusive** — event-driven or push mode; bit-perfect when the stream format matches
   the device mix format. Good fallback and simpler to get running first.
3. **WASAPI shared** — last resort; the system mixer may resample, so it is *not* bit-perfect.
   Only for "it plays" testing.

**Crate choice:** the `windows` crate (full `mmdeviceapi`/`audclient`) — there is no mature
Rust WDM-KS crate, and `cpal` does not expose exclusive mode or IEC 61937 packing well. Use
`IMMDeviceEnumerator` for device enumeration (replaces `hdmi_ports`/`auto_device`),
`IAudioClient` for exclusive mode, and feed it the already-ported `spdif.rs` bursts for
passthrough.

**ELD / HDMI info:** ALSA reads ELD from the hdmi-info control. Windows exposes display info
differently (via the device's `IAudioClient`/display path); at plan level, detect passthrough
capability from the device mix format and let `spdif.rs` do the rest. Accept that HDMI port
*names* may be less rich than Linux — show what the enumerator gives.

**Milestone shape:** get WASAPI shared playing first (proves the seam), then WASAPI exclusive
(bit-perfect), then WDM-KS + IEC 61937 passthrough (parity with Linux HDMI).

### 2. FFmpeg — dynamic, shipped as DLLs

CLAUDE.md's rule is *dynamically linked, not bundled*, and ffmpeg-next 9.1 is built without the
`static` feature. On Windows, keep that:

- Build ffmpeg-next against a **shared** FFmpeg (set `FFMPEG_DIR` / pkg-config equivalent), and
  **ship the four DLLs** next to the exe: `avcodec`, `avformat`, `avutil`, `swresample`
  (+ `bluray.dll` for libbluray).
- A gnu/shared FFmpeg build from the official BtbN or gyan.dev builds works.
- The binary is then non-portable to a machine without those DLLs — same trade-off as today,
  just now the DLLs travel with it.

*(Alternative, deferred: component-restricted static via ffmpeg-sys-next's `static` feature —
~8–12 MB. Keep it a follow-up, not the first move, to honour the "don't make FFmpeg static"
rule without asking.)*

### 3. libbluray

`src/bluray.rs` is a 420-line FFI wrapper (ISO 9660 + ATS title tables on top of libbluray).
libbluray builds on Windows (MSVC/mingw). Ship `bluray.dll` alongside FFmpeg. The two `libc::`
calls (free, SEEK_SET) get Windows branches per the table above. SACD/DVD-A parsing is pure Rust
and ports as-is.

### 4. GTK 4 on Windows

gtk4 0.11 with the `v4_12` feature needs a **GTK ≥ 4.12 runtime**. Two routes:

- **MSYS2 mingw-w64** (`mingw-w64-x86_64-gtk4`) — the pragmatic path; build and run there, ship
  the GTK4 DLLs.
- **gng** (gtk-rs's own Windows packaging) — provides GTK4 runtime installers.

**This is why daemon-first matters:** the `--no-default-features` build needs no GTK at all. The
Android companion app talks to it over HTTP + mDNS, so a daemon-only `barfoo.exe` is immediately
useful and unblocks everything except the GUI.

## External tools (subprocesses)

barfoo shells out to: `ffmpeg`, `flac`, `metaflac`, `lame`, `wavpack` (wv), and `curl`.

- `curl` — **built into Windows** (System32, since Win10 1803). Free.
- `ffmpeg` — shipped as the DLL set above (the exe too, or link the DLLs).
- `flac`, `metaflac`, `lame`, `wavpack` — **ship the Windows binaries** next to the exe, or find
  them on `PATH` and degrade gracefully. Recommend bundling: they are small, and the converter /
  tagger / MP3-repair paths depend on them.

Add a small resolver: look next to the exe first, then `PATH`, and surface a clear error if a
tool is missing (the tag/convert paths already `Command::new` and check status).

## Paths and config

`src/config.rs` resolves `XDG_CONFIG_HOME`/`HOME`/`XDG_DATA_HOME`. On Windows:

- Config → `%APPDATA%\barfoo\config`
- Data (SQLite, cache) → `%LOCALAPPDATA%\barfoo`

Keep the XDG names as an override (the `BARFOO_LIBRARY`/`BARFOO_DEVICE`/`BARFOO_RENDERER` env
vars already exist). The config file's text format is unchanged. DB-stored paths are strings, so
they survive; only *new* scans use `\` separators (Rust's `Path` handles both).

**Case-insensitive filesystem:** library scans may need a dedupe pass so `Track.flac` and
`track.flac` aren't double-listed. Note it; handle in the scanner.

## Firewall and mDNS

`mdns-sd` (UDP 5353) and `httpd.rs` (TCP) will trigger the **Windows Firewall prompt** on first
run. Document it; the daemon's phone-output path depends on it.

## DST decoder

`src/dst.rs` already picks AVX2 vs portable at run time via `is_x86_feature_detected` — it works
on x86-64 Windows unchanged. The portable path covers the rest. No work.

## Milestones

| # | Milestone | Output | Rough effort |
|---|---|---|---|
| **M0** | Cross-check | `cargo check --target x86_64-pc-windows-msvc` (needs `rustup target add`) — flushes out the libc/paths issues before any runtime work. | hours |
| **M1** | **Daemon-only on Windows** | `barfoo.exe --no-default-features`: WASAPI shared output, FFmpeg + bluray DLLs, tool resolver, Windows paths, the libc branches. Plays a library, serves the Android app. | 2–4 focused days |
| **M2** | Bit-perfect output | WASAPI exclusive, then WDM-KS + IEC 61937 passthrough; HDMI device enumeration. | 2–3 days |
| **M3** | GUI on Windows | MSYS2 GTK4 build, ship GTK4 DLLs, the full app. | ~1 week (mostly packaging) |
| **M4** | Packaging | Zip (exe + DLLs + tools), optional Inno Setup installer, code signing, firewall docs. | 1–2 days |

**Recommended order:** M0 → M1 → M2 → M3 → M4. M1 is the keystone: it proves FFmpeg, bluray,
paths, tools, and the output seam with no GTK in the way, and it's already a shippable product
(daemon + phone app).

## Risks

- **WDM-KS bit-perfect on Windows** is the least-trodden path; WASAPI exclusive is the safer
  first target. Sequence M2 accordingly.
- **HDMI port naming / ELD** may be less informative than Linux's hdmi-info control — cosmetic.
- **GTK 4.12+ on MSYS2** — verify the MSYS2 gtk4 package is ≥ 4.12 before committing to M3.
- **Bundled tools** increase the zip size (flac+lame+wavpack+metaflac are a few MB total) —
  acceptable.

## What does *not* change

- The Android app (HTTP + mDNS, unchanged).
- The config file format, the SQLite schema, the ISO/SACD/DVD-A parsers, DST, ReplayGain,
  titlefmt, cue, mp3fix, rg, convert, spdif packing.
- The two build shapes (GUI default, daemon-only).