//! The converter uses native FLAC and WavPack encoders, and libavcodec's for MP3 and AAC. MKA is the
//! native encoder's FLAC, put into Matroska by `mux::mka`.
//!
//! Untouched audio stays bit-exact: when no remix, resample or bit-depth reduction is
//! asked for, samples go to the encoder as decoded. Otherwise the work is done in 64-bit
//! float and quantised once at the end, with TPDF dither below 32 bits.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::crew::{self, Crew, Worker};
use crate::decode::{Decoder, PcmFormat};
use crate::demux::Picture;
use crate::flac::encoder::{Config as FlacConfig, Encoder as FlacEncoder};
use crate::lossy;
use crate::mux::mka;
use crate::tags;
use crate::titlefmt::{self, Fields};
use crate::track::Track;
use crate::vectors::vectors;
use anyhow::{anyhow, bail, Context, Result};
use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod quantiser;
use quantiser::Quantiser;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Codec {
    Flac,
    WavPack,
    Mp3,
    Aac,
    /// FLAC in a Matroska file.
    Mka,
    /// The source's own compressed audio in a Matroska file, not converted (`original`).
    Original,
}

/// The window remembers a codec by its place here: new ones go to the end.
pub const CODECS: [(Codec, &str); 6] =
    [(Codec::Flac, "FLAC"), (Codec::WavPack, "WavPack"), (Codec::Mp3, "MP3 (LAME)"), (Codec::Aac, "AAC (FFmpeg)"), (Codec::Mka, "MKA (FLAC in Matroska)"),
     (Codec::Original, "MKA (original track, not converted)")];

impl Codec {
    pub fn ext(self) -> &'static str {
        match self {
            Codec::Flac => "flac",
            Codec::WavPack => "wv",
            Codec::Mp3 => "mp3",
            Codec::Aac => "m4a",
            Codec::Mka | Codec::Original => "mka",
        }
    }

    /// Quality settings offered, and the default among them.
    pub fn qualities(self) -> (&'static [&'static str], usize) {
        match self {
            Codec::Flac | Codec::Mka => (
                &["Level 0 (fastest)", "Level 1", "Level 2", "Level 3", "Level 4", "Level 5", "Level 6", "Level 7", "Level 8 (smallest)"],
                5,
            ),
            Codec::Original => (&["Original, nothing changed"], 0),
            // foobar2000's WavPack preset: compression mode, extra processing off by default.
            Codec::WavPack => (&["Fast", "Normal", "High", "Very high", "High, extra processing", "Very high, extra processing"], 1),
            // foobar2000's LAME slider: CBR 320 at the top, then VBR V0 to V9; V2 by default.
            Codec::Mp3 => (
                &["CBR 320 kbps", "VBR V0 (~245 kbps)", "VBR V1 (~225 kbps)", "VBR V2 (~190 kbps)", "VBR V3 (~175 kbps)",
                  "VBR V4 (~165 kbps)", "VBR V5 (~130 kbps)", "VBR V6 (~115 kbps)", "VBR V7 (~100 kbps)", "VBR V8 (~85 kbps)",
                  "VBR V9 (~65 kbps)"],
                3,
            ),
            Codec::Aac => (&["320 kbps per stereo pair", "256 kbps per stereo pair", "192 kbps per stereo pair", "160 kbps per stereo pair", "128 kbps per stereo pair"], 1),
        }
    }

    pub fn lossy(self) -> bool {
        matches!(self, Codec::Mp3 | Codec::Aac)
    }
}

/// Output channel layouts, FFmpeg channel ids in WAV order.
pub const LAYOUTS: [(&str, &[i32]); 5] = [
    ("Mono", &[2]),
    ("Stereo", &[0, 1]),
    ("4.0", &[0, 1, 4, 5]),
    ("5.1", &[0, 1, 2, 3, 4, 5]),
    ("7.1", &[0, 1, 2, 3, 4, 5, 9, 10]),
];

pub const RATES: [u32; 8] = [44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000];
pub const BITS: [u8; 3] = [16, 24, 32];

/// WavPack's hybrid mode: a lossy file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hybrid {
    /// For two channels.
    pub kbps: u32,
    /// Also a correction file (.wvc), which makes it lossless.
    pub correction: bool,
}
/// The bitrates offered for it.
pub const HYBRID_KBPS: [u32; 6] = [196, 256, 320, 384, 512, 1024];

/// ReplayGain applied to the audio before it reaches the encoder, from the source's tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum InputGain {
    #[default]
    Off,
    Track,
    /// Album gain, or track gain for a track without one.
    Album,
}

/// A ReplayGain scan of the converted files, written into their tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum OutputScan {
    #[default]
    Off,
    /// Track gain and peak.
    Tracks,
    /// Track gain, and album gain for the files of each album (by tags, as "Scan as albums").
    Albums,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub codec: Codec,
    pub quality: usize,
    /// For WavPack. None: lossless.
    pub hybrid: Option<Hybrid>,
    /// None: as the source.
    pub bits: Option<u8>,
    pub rate: Option<u32>,
    pub precision: u8,
    /// Index into LAYOUTS.
    pub layout: Option<usize>,
    /// Mix as foobar2000 does (its table for stereo and mono; not normalised, LFE included)
    /// instead of the normalised ITU mix.
    pub foobar_downmix: bool,
    /// None: next to the source file.
    pub folder: Option<PathBuf>,
    /// Title-formatting pattern for the file name; '/' makes folders.
    pub pattern: String,
    pub overwrite: bool,
    pub input_gain: InputGain,
    /// Lower the input gain so the source's peak doesn't clip.
    pub prevent_clipping: bool,
    pub scan_output: OutputScan,
    /// How many tracks at once. None: as many as turn out to be fastest.
    pub threads: Option<usize>,
}

pub const DEFAULT_PATTERN: &str = "%album artist%/[%date% - ]%album%/[%discnumber%.]%tracknumber%. %title%";

pub enum Progress {
    /// Job index, how far through it (0 to 1).
    At(usize, f64),
    /// Job index and the output file, or why it failed. `Ok` may carry a note.
    Done(usize, Result<(PathBuf, String), String>),
    /// How many threads there are now, and what was found out about them.
    Threads(usize, Option<String>),
    /// The seconds that converting will still take, about.
    Left(f64),
    /// The ReplayGain scan of the converted files, after the last one: how far (0 to 1).
    Scanning(f64),
    /// A converted file's scan: what was written to its tags, or why not.
    Scanned(usize, Result<String, String>),
    Finished,
}

/// Where a track would be written.
pub fn output_path(t: &Track, fields: &Fields, s: &Settings) -> PathBuf {
    let name = titlefmt::sanitize(&titlefmt::format(&s.pattern, fields));
    let dir = match &s.folder {
        Some(f) => f.clone(),
        None => Path::new(&t.path).parent().map(Path::to_path_buf).unwrap_or_default(),
    };
    dir.join(format!("{name}.{}", s.codec.ext()))
}

/// Convert `tracks` on background threads. Set `cancel` to stop.
pub fn spawn(tracks: Vec<Track>, settings: Settings, cancel: Arc<AtomicBool>) -> Receiver<Progress> {
    let (tx, rx) = channel();
    let crew = Crew::new(&tracks, settings.threads);
    let threads = crew.size;
    let _ = tx.send(Progress::Threads(crew.threads(), None));
    let tracks = Arc::new(tracks);
    let next = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicUsize::new(threads));
    // The converted files, for the scan after the last one.
    let outputs: Arc<std::sync::Mutex<Vec<Option<PathBuf>>>> = Arc::new(std::sync::Mutex::new(vec![None; tracks.len()]));
    let taken = Arc::new(Taken::new(&tracks));
    for _ in 0..threads {
        let (tracks, next, running, tx, cancel, s, outputs, taken) =
            (tracks.clone(), next.clone(), running.clone(), tx.clone(), cancel.clone(), settings.clone(), outputs.clone(), taken.clone());
        let crew = crew.clone();
        std::thread::spawn(move || {
            let worker = RefCell::new(Worker::new(crew));
            while worker.borrow_mut().enter(&cancel) {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= tracks.len() || cancel.load(Ordering::Relaxed) {
                    break;
                }
                worker.borrow_mut().begin(i);
                let t = &tracks[i];
                let _doing = crate::crashlog::Doing::new(format!("{} #{} ({}) as {:?}", t.path, t.subtrack, t.codec, s.codec));
                let work = || convert(&tracks[i], &s, &taken, &cancel, &|f| {
                    let _ = tx.send(Progress::At(i, f));
                    let mut worker = worker.borrow_mut();
                    let (change, left) = worker.progress(f);
                    if let Some(c) = change {
                        let _ = tx.send(Progress::Threads(c.threads, c.note));
                    }
                    if let Some(left) = left {
                        let _ = tx.send(Progress::Left(left));
                    }
                    if f < 1.0 {
                        worker.hold(&cancel);
                    }
                });
                // A fault with one track mustn't end the thread, which others wait for.
                let r = catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|p| Err(anyhow!("barfoo failed converting it ({})", crate::errlog::panic_text(&*p))));
                if r.is_err() {
                    worker.borrow_mut().failed();
                }
                if let Ok((path, _)) = &r {
                    outputs.lock().unwrap()[i] = Some(path.clone());
                }
                let _ = tx.send(Progress::Done(i, r.map_err(|e| format!("{e:#}"))));
            }
            drop(worker);
            if running.fetch_sub(1, Ordering::SeqCst) == 1 {
                taken.remove_empty_folders();
                if s.scan_output != OutputScan::Off && !cancel.load(Ordering::Relaxed) {
                    let outputs = std::mem::take(&mut *outputs.lock().unwrap());
                    if let Err(p) = catch_unwind(AssertUnwindSafe(|| scan_outputs(&outputs, s.scan_output, s.threads, &cancel, &tx))) {
                        crate::errlog::report("ReplayGain", &format!("the converted files weren't scanned: barfoo failed ({})", crate::errlog::panic_text(&*p)));
                    }
                }
                let _ = tx.send(Progress::Finished);
            }
        });
    }
    rx
}

/// Measure the converted files' loudness and write ReplayGain tags into them: track gain, and
/// with `Albums` album gain for the files of each album (by tags). `outputs` is by job.
fn scan_outputs(outputs: &[Option<PathBuf>], mode: OutputScan, threads: Option<usize>, cancel: &Arc<AtomicBool>, tx: &std::sync::mpsc::Sender<Progress>) {
    let at_once = threads.unwrap_or_else(crew::cores);
    let probed = side_by_side(outputs.len(), at_once, |i| outputs[i].as_ref().map(|p| crate::decode::probe_file(&p.to_string_lossy())));
    // The converted files as tracks, and which job each is.
    let mut jobs = Vec::new();
    let mut tracks = Vec::new();
    for (i, found) in probed.into_iter().enumerate() {
        let Some(found) = found.unwrap_or_else(|| Some(Err(anyhow!("reading the new file crashed")))) else { continue };
        match found.map(|t| t.into_iter().next()) {
            Ok(Some(t)) => {
                jobs.push(i);
                tracks.push(t);
            }
            Ok(None) => {
                let _ = tx.send(Progress::Scanned(i, Err("no audio found to scan".into())));
            }
            Err(e) => {
                let _ = tx.send(Progress::Scanned(i, Err(format!("{e:#}"))));
            }
        }
    }
    if tracks.is_empty() {
        return;
    }
    let n = tracks.len();
    let rx = crate::rg::spawn(tracks.clone(), threads, cancel.clone());
    let mut at = vec![0.0f64; n];
    let mut measured: Vec<Option<Result<crate::rg::Measure, String>>> = (0..n).map(|_| None).collect();
    let mut last = 0.0;
    while let Ok(p) = rx.recv() {
        match p {
            crate::rg::Progress::At(i, f) => at[i] = f,
            crate::rg::Progress::Done(i, r) => {
                at[i] = 1.0;
                measured[i] = Some(r);
            }
            crate::rg::Progress::Finished => break,
        }
        let f = at.iter().sum::<f64>() / n as f64;
        if f - last >= 0.01 {
            let _ = tx.send(Progress::Scanning(f));
            last = f;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let measures: Vec<Option<&crate::rg::Measure>> = measured.iter().map(|m| m.as_ref().and_then(|m| m.as_ref().ok())).collect();
    let key = |k: usize| (mode == OutputScan::Albums).then(|| crate::rg::album_key(crate::rg::Mode::ByTags, &tracks[k], &tags::fields(&tracks[k]))).flatten();
    let keys: Vec<Option<String>> = side_by_side(n, at_once, key).into_iter().map(Option::flatten).collect();
    let albums = crate::rg::albums(&keys, &measures);
    side_by_side(n, at_once, |k| {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let t = &tracks[k];
        let r = match &measured[k] {
            Some(Ok(m)) => {
                let mut f = Fields::new();
                let mut said = Vec::new();
                if let Some(g) = crate::rg::gain(&m.blocks) {
                    f.insert("replaygain_track_gain".into(), crate::rg::fmt_gain(g));
                    f.insert("replaygain_track_peak".into(), crate::rg::fmt_peak(m.peak));
                    said.push(format!("track {}", crate::rg::fmt_gain(g)));
                }
                if let Some((Some(g), p)) = albums[k] {
                    f.insert("replaygain_album_gain".into(), crate::rg::fmt_gain(g));
                    f.insert("replaygain_album_peak".into(), crate::rg::fmt_peak(p));
                    said.push(format!("album {}", crate::rg::fmt_gain(g)));
                }
                if f.is_empty() {
                    Err("too quiet or too short to measure".to_string())
                } else {
                    tags::read_t(t)
                        .and_then(|cur| tags::write_t(t, &cur, &f))
                        .map(|_| format!("ReplayGain {}", said.join(", ")))
                        .map_err(|e| format!("ReplayGain tags not written: {e:#}"))
                }
            }
            Some(Err(e)) => Err(format!("ReplayGain scan failed: {e}")),
            None => Err("ReplayGain scan didn't finish".into()),
        };
        let _ = tx.send(Progress::Scanned(jobs[k], r));
    });
}

/// What `work` makes of each number below `n`, on several threads: on a disk or a share they mostly wait. None where it failed.
fn side_by_side<T: Send>(n: usize, threads: usize, work: impl Fn(usize) -> T + Sync) -> Vec<Option<T>> {
    let (next, all) = (AtomicUsize::new(0), std::sync::Mutex::new((0..n).map(|_| None).collect::<Vec<_>>()));
    std::thread::scope(|s| {
        for _ in 0..threads.min(n) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    return;
                }
                if let Ok(made) = catch_unwind(AssertUnwindSafe(|| work(i))) {
                    all.lock().unwrap()[i] = Some(made);
                }
            });
        }
    });
    all.into_inner().unwrap()
}

/// What the encoder can take, adjusted from what was asked.
struct Plan {
    precision: u8,
    layout: Vec<i32>,
    rate: u32,
    bits: u8,
    notes: Vec<String>,
}

fn plan(fmt: &PcmFormat, s: &Settings) -> Plan {
    let mut notes = Vec::new();
    let mut layout = match s.layout {
        Some(i) => LAYOUTS[i].1.to_vec(),
        None => source_layout(&fmt.chmap),
    };
    // Atmos can be rendered for more speakers than these hold.
    if matches!(s.codec, Codec::Flac | Codec::Mka | Codec::Aac) && (layout.len() > 8 || s.codec == Codec::Aac && layout.contains(&12)) {
        layout = LAYOUTS[4].1.to_vec();
        let what = if s.codec != Codec::Aac { "FLAC can't hold more than 8 channels" } else { "AAC can't hold these channels" };
        notes.push(format!("{what}: mixed to 7.1"));
    }
    let mut rate = s.rate.unwrap_or(fmt.rate);
    let mut bits = s.bits.unwrap_or(fmt.bits).clamp(16, 32);
    match s.codec {
        Codec::Mp3 => {
            if layout.len() > 2 {
                layout = LAYOUTS[1].1.to_vec();
                notes.push("MP3 holds at most 2 channels: downmixed to stereo".into());
            }
            if rate > 48000 {
                let r = if rate % 44100 == 0 { 44100 } else { 48000 };
                notes.push(format!("MP3 goes up to 48 kHz: resampled to {} kHz", r as f64 / 1000.0));
                rate = r;
            }
            bits = 24;
        }
        Codec::Aac => {
            if rate > 96000 {
                while rate > 96000 {
                    rate /= 2;
                }
                notes.push(format!("AAC goes up to 96 kHz: resampled to {} kHz", rate as f64 / 1000.0));
            }
            bits = 24;
        }
        Codec::Flac | Codec::Mka | Codec::WavPack | Codec::Original => {}
    }
    // A rate the format hasn't got becomes the next one up that it has.
    if let Some(spec) = lossy_spec(s.codec, s.quality, layout.len()) {
        if let Some(&r) = spec.rates().iter().find(|&&r| r >= rate).filter(|&&r| r != rate) {
            notes.push(format!("{} has no {} Hz: resampled to {} kHz", if s.codec == Codec::Mp3 { "MP3" } else { "AAC" }, rate, r as f64 / 1000.0));
            rate = r;
        }
    }
    Plan { layout, rate, bits, notes, precision: s.precision }
}

/// The source's channels in WAV order, as far as WAV can describe them.
fn source_layout(chmap: &[i32]) -> Vec<i32> {
    let mask = crate::speakers::wav_mask(chmap);
    if mask == 0 { chmap.to_vec() } else { crate::speakers::order(mask.into(), chmap.len()) }
}

/// Mix weights, `[output][input]`. Missing channels fold into their neighbours with the usual
/// ITU-R BS.775 coefficients (centre and surrounds at -3 dB, LFE dropped); front outputs
/// that receive several channels are scaled so they cannot clip, and surround outputs that
/// merge side and back channels (7.1 to 5.1) add them at -3 dB each. Mono has the centre at full level,
/// left and right at -3 dB and the surrounds at -6 dB, scaled as the front outputs.
pub fn matrix(input: &[i32], output: &[i32]) -> Vec<Vec<f64>> {
    fold(input, output, false)
}

/// The same folding as `matrix`, but with `foobar` in foobar2000's manner: nothing is scaled
/// down to prevent clipping and a missing LFE is mixed into the fronts at full level. Used for
/// targets foobar2000's own stereo/mono table doesn't cover (5.1 or 7.1 to 4.0, 7.1 to 5.1).
pub fn fold(input: &[i32], output: &[i32], foobar: bool) -> Vec<Vec<f64>> {
    const H: f64 = std::f64::consts::FRAC_1_SQRT_2;
    let has = |id: i32| output.contains(&id);
    let mut m = vec![vec![0.0; input.len()]; output.len()];
    // An unlabelled layout can contain several -1 IDs. Looking up each
    // by name would mix them all into the first channel.
    if input == output {
        for (i, row) in m.iter_mut().enumerate() {
            row[i] = 1.0;
        }
        return m;
    }
    let input = &crate::speakers::named(input)[..];
    let put = |m: &mut Vec<Vec<f64>>, out: i32, i: usize, w: f64| {
        if let Some(o) = output.iter().position(|&x| x == out) {
            m[o][i] += w;
        }
    };
    let mono_in = input.len() == 1;
    for (i, &id) in input.iter().enumerate() {
        if mono_in {
            // A mono source plays from every front speaker, as foobar2000's mono to stereo.
            for f in [0, 1, 2] {
                if has(f) && (f != 2 || !has(0)) {
                    put(&mut m, f, i, 1.0);
                }
            }
            continue;
        }
        if has(id) {
            put(&mut m, id, i, 1.0);
            continue;
        }
        let left = matches!(id, 0 | 4 | 6 | 9 | 12 | 15);
        let pair = |l: i32, r: i32| if left { l } else { r };
        match id {
            3 if foobar && has(0) => {
                put(&mut m, 0, i, 1.0);
                put(&mut m, 1, i, 1.0);
            }
            3 if foobar && has(2) => put(&mut m, 2, i, 1.0),
            3 => {} // LFE
            2 | 8 if has(0) => {
                // Centre or back centre into the front pair (or the back pair for back centre).
                let (l, r) = if id == 8 && has(4) { (4, 5) } else if id == 8 && has(9) { (9, 10) } else { (0, 1) };
                put(&mut m, l, i, H);
                put(&mut m, r, i, H);
            }
            4 | 5 | 9 | 10 => {
                let (back, side) = (pair(4, 5), pair(9, 10));
                if has(back) {
                    put(&mut m, back, i, 1.0);
                } else if has(side) {
                    put(&mut m, side, i, 1.0);
                } else if has(0) {
                    put(&mut m, pair(0, 1), i, H);
                } else {
                    put(&mut m, 2, i, 0.5);
                }
            }
            // Speakers above: into the other ones above, else those below them.
            12 | 14 | 15 | 17 if has(0) => {
                let (near, far) = if id < 15 { (pair(12, 14), pair(15, 17)) } else { (pair(15, 17), pair(12, 14)) };
                let below = if id < 15 { [pair(0, 1); 3] } else { [pair(4, 5), pair(9, 10), pair(0, 1)] };
                if let Some(to) = [near, far].iter().chain(&below).find(|t| has(**t)) {
                    put(&mut m, *to, i, H);
                }
            }
            0 | 1 | 6 | 7 if has(0) => put(&mut m, pair(0, 1), i, 1.0),
            // Into the centre alone: what stereo made of them has in mono.
            0 | 1 | 6 | 7 => put(&mut m, 2, i, H),
            12 | 14 | 15 | 17 => put(&mut m, 2, i, 0.5),
            _ if has(2) => put(&mut m, 2, i, 1.0),
            _ if has(0) => {
                put(&mut m, 0, i, H);
                put(&mut m, 1, i, H);
            }
            _ => {}
        }
    }
    for (o, row) in m.iter_mut().enumerate() {
        let sum: f64 = row.iter().sum();
        let count = row.iter().filter(|w| **w != 0.0).count();
        if count > 1 && matches!(output[o], 4 | 5 | 9 | 10) && row.iter().all(|w| *w == 0.0 || *w == 1.0) {
            row.iter_mut().for_each(|w| *w *= H);
        } else if sum > 1.0 && !foobar {
            row.iter_mut().for_each(|w| *w /= sum);
        }
    }
    m
}

/// foobar2000's "Downmix channels to stereo / mono": a fixed per-speaker table, summed without
/// normalisation, LFE at full level. None when it doesn't apply (already that layout, or
/// speakers outside its table), in which case foobar2000 leaves the audio alone too.
pub fn foobar_matrix(input: &[i32], output: &[i32]) -> Option<Vec<Vec<f64>>> {
    const H: f64 = std::f64::consts::FRAC_1_SQRT_2;
    let lr = |id: i32| -> Option<(f64, f64)> {
        Some(match id {
            0 => (1.0, 0.0),
            1 => (0.0, 1.0),
            2 => (H, H),
            3 => (1.0, 1.0),
            4 => (H, 0.0),
            5 => (0.0, H),
            6 => (H, 0.0),
            7 => (0.0, H),
            8 => (H, H),
            9 => (H, 0.0),
            10 => (0.0, H),
            _ => return None,
        })
    };
    let input = &crate::speakers::named(input)[..];
    let coef: Vec<(f64, f64)> = input.iter().map(|&id| lr(id)).collect::<Option<_>>()?;
    match output {
        [0, 1] if input != [0, 1] && input != [2] => Some(vec![coef.iter().map(|c| c.0).collect(), coef.iter().map(|c| c.1).collect()]),
        [2] if input != [2] => Some(vec![coef.iter().map(|c| (c.0 + c.1) * 0.5).collect()]),
        _ => None,
    }
}

/// For a matrix that only moves channels: which input feeds each output (None: silent).
pub fn as_permutation(m: &[Vec<f64>]) -> Option<Vec<Option<usize>>> {
    m.iter()
        .map(|row| {
            let nz: Vec<usize> = (0..row.len()).filter(|&i| row[i] != 0.0).collect();
            match nz.as_slice() {
                [] => Some(None),
                [i] if row[*i] == 1.0 => Some(Some(*i)),
                _ => None,
            }
        })
        .collect()
}

/// WAV channel mask for the layout (0 when it cannot be described).
fn channel_mask(layout: &[i32]) -> u32 {
    if layout.is_sorted() { crate::speakers::wav_mask(layout) } else { 0 }
}

/// What barfoo's FLAC encoder is to make of a pump's audio: compression level `quality`, the
/// tags, and the channel mask as the `flac` program stores it.
fn flac_config(pump: &Pump, quality: usize, fields: &Fields) -> FlacConfig {
    let mut c = FlacConfig::new(pump.rate, pump.out_ch as u32, pump.bits as u32);
    c.level = quality as u32;
    // Several artists are a comment each.
    c.tags = tags::writable_fields(fields)
        .flat_map(|(k, v)| tags::split_values(k, v).into_iter().map(move |v| format!("{}={v}", tags::vorbis_key(k))))
        .collect();
    c.channel_mask = Some(channel_mask(&pump.layout)).filter(|m| *m != 0);
    // An unusual sample rate is no reason to refuse a file.
    c.streamable_subset = false;
    c
}

/// What `lossy` is to encode as for a codec and its quality setting; None for the lossless ones.
fn lossy_spec(codec: Codec, quality: usize, channels: usize) -> Option<lossy::Spec> {
    match codec {
        // foobar2000's LAME slider: CBR 320, then -V 0 to 9.
        Codec::Mp3 => Some(match quality {
            0 => lossy::Spec::Mp3Cbr(320),
            q => lossy::Spec::Mp3Vbr((q as u32 - 1).min(9)),
        }),
        Codec::Aac => Some(lossy::Spec::Aac([320, 256, 192, 160, 128][quality.min(4)] * channels.div_ceil(2) as u32)),
        Codec::Flac | Codec::Mka | Codec::WavPack | Codec::Original => None,
    }
}

/// Makes the output's channels from the source's: `mix` has a row of weights for each.
struct Mixer {
    in_ch: usize,
    out_ch: usize,
    /// The channels that are heard, each with its weights in the outputs, by fours, for samples of 32 bits.
    columns: Vec<(usize, [[f64; 4]; 2])>,
    /// The one weight of all where each channel stays what it is, for samples of 32 bits.
    level: Option<f64>,
    mix: Vec<Vec<f64>>,
}

impl Mixer {
    fn new(mix: Vec<Vec<f64>>, in_ch: usize) -> Self {
        let mut columns = Vec::new();
        if mix.len() <= 8 {
            for c in 0..in_ch {
                let mut weights = [[0.0; 4]; 2];
                for (o, row) in mix.iter().enumerate() {
                    weights[o / 4][o % 4] = row[c] / 2147483648.0;
                }
                if weights != [[0.0; 4]; 2] {
                    columns.push((c, weights));
                }
            }
        }
        let first = mix.first().and_then(|row| row.first()).copied().unwrap_or_default();
        let stays = mix.len() == in_ch && mix.iter().enumerate().all(|(o, row)| row.iter().enumerate().all(|(c, w)| *w == if o == c { first } else { 0.0 }));
        Mixer { in_ch, out_ch: mix.len(), columns, level: stays.then_some(first / 2147483648.0), mix }
    }

    /// `out` gets the frames of `data`.
    fn run(&self, data: &[i32], out: &mut Vec<f64>) {
        let len = data.len() / self.in_ch * self.out_ch;
        if let Some(level) = self.level {
            out.resize(len, 0.0);
            return scale(data, level, out);
        }
        // There is room for whole fours after the last frame.
        out.resize(len + 8, 0.0);
        match self.out_ch {
            0..=4 => mix_by_fours::<1>(data, self.in_ch, &self.columns, self.out_ch, out),
            5..=8 => mix_by_fours::<2>(data, self.in_ch, &self.columns, self.out_ch, out),
            _ => {
                for (to, from) in out.chunks_exact_mut(self.out_ch).zip(data.chunks_exact(self.in_ch)) {
                    for (to, row) in to.iter_mut().zip(&self.mix) {
                        *to = row.iter().zip(from).map(|(w, v)| w * *v as f64).sum::<f64>() / 2147483648.0;
                    }
                }
            }
        }
        out.truncate(len);
    }
}

vectors! {
    fn scale(data: &[i32], level: f64, out: &mut [f64]) {
        for (to, v) in out.iter_mut().zip(data) {
            *to = f64::from(*v) * level;
        }
    }
}

vectors! {
    /// All outputs together, one source channel after the other.
    fn mix_by_fours<const N: usize>(data: &[i32], in_ch: usize, columns: &[(usize, [[f64; 4]; 2])], out_ch: usize, out: &mut [f64]) {
        for (f, from) in data.chunks_exact(in_ch).enumerate() {
            let mut sums = [[0.0; 4]; N];
            for (c, weights) in columns {
                let v = from[*c] as f64;
                for (sums, weights) in sums.iter_mut().zip(weights) {
                    for (sum, w) in sums.iter_mut().zip(weights) {
                        *sum += w * v;
                    }
                }
            }
            for (to, sums) in out[f * out_ch..][..4 * N].as_chunks_mut::<4>().0.iter_mut().zip(&sums) {
                *to = *sums;
            }
        }
    }
}

/// Decoded audio on its way to an encoder: remixed, resampled and quantised as planned.
struct Pump {
    mixer: Mixer,
    /// The mix when it only moves channels: then samples go through untouched.
    perm: Option<Vec<Option<usize>>>,
    resampler: Option<crate::soxr::Stream<f64>>,
    q: Quantiser,
    /// Work in float (remix, resample or fewer bits); otherwise copy samples bit-exact.
    float: bool,
    in_ch: usize,
    out_ch: usize,
    bits: u8,
    rate: u32,
    layout: Vec<i32>,
    /// Of what comes out, how many frames are from before the track and how many are the track's.
    part: (u64, u64),
}

impl Pump {
    fn new(fmt: &PcmFormat, p: &Plan, mix: Vec<Vec<f64>>) -> Result<Self> {
        let perm = as_permutation(&mix);
        let resampler = if p.rate != fmt.rate { Some(crate::soxr::Stream::double(p.layout.len(), fmt.rate, p.rate, p.precision)?) } else { None };
        let float = perm.is_none() || resampler.is_some() || p.bits < fmt.bits;
        let q = Quantiser::new(p.bits);
        Ok(Pump { mixer: Mixer::new(mix, fmt.channels as usize), perm, resampler, q, float, in_ch: fmt.channels as usize, out_ch: p.layout.len(), bits: p.bits, rate: p.rate, layout: p.layout.clone(), part: (0, u64::MAX) })
    }

    /// Go to `start` seconds within the decoder's track. A resampler takes what it isn't given for silence, so it
    /// gets a little of the sound before and after the track too: tracks that follow each other then join.
    fn begin(&mut self, dec: &mut Decoder, start: f64) -> Result<()> {
        if self.resampler.is_some() {
            self.part = dec.widen(start, self.rate)?;
        } else if start > 0.0 {
            dec.seek(start)?;
        }
        Ok(())
    }

    /// Of resampled audio what belongs to the track.
    fn cut<'a>(&mut self, data: &'a [f64]) -> &'a [f64] {
        let frames = (data.len() / self.out_ch) as u64;
        let skip = self.part.0.min(frames);
        let keep = self.part.1.min(frames - skip);
        self.part.0 -= skip;
        // Without an end it stays so.
        if self.part.1 != u64::MAX {
            self.part.1 -= keep;
        }
        &data[skip as usize * self.out_ch..(skip + keep) as usize * self.out_ch]
    }

    /// Give all of `dec` to `put`, as interleaved samples left-justified in i32. `progress` gets
    /// the source frames done so far.
    fn run(&mut self, dec: &mut Decoder, put: &mut dyn FnMut(&[i32]) -> Result<()>, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
        let (in_ch, out_ch) = (self.in_ch, self.out_ch);
        // The encoder can borrow the decoded chunk when no samples move.
        let direct = !self.float && in_ch == out_ch
            && self.perm.as_ref().is_some_and(|p| p.iter().copied().eq((0..in_ch).map(Some)));
        let (mut buf, mut mixed): (Vec<i32>, Vec<f64>) = Default::default();
        let mut done = 0u64;
        while let Some(chunk) = dec.next()? {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            buf.clear();
            let frames = chunk.data.len() / in_ch;
            if self.float {
                self.mixer.run(&chunk.data, &mut mixed);
                if let Some(r) = self.resampler.as_mut() {
                    mixed = r.run(Some(&mixed))?;
                }
                let data = self.cut(&mixed);
                self.q.run(data, &mut buf);
            } else if !direct {
                let perm = self.perm.as_ref().unwrap();
                for src in chunk.data.chunks_exact(in_ch) {
                    buf.extend(perm.iter().map(|p| p.map_or(0, |i| src[i])));
                }
            }
            put(if direct { &chunk.data } else { &buf })?;
            done += frames as u64;
            progress(done);
            if self.part.1 == 0 {
                return Ok(());
            }
        }
        if let Some(r) = self.resampler.as_mut() {
            buf.clear();
            let tail = r.run(None)?;
            let tail = self.cut(&tail);
            self.q.run(tail, &mut buf);
            put(&buf)?;
        }
        Ok(())
    }

    /// `run` into LAME or FFmpeg's AAC encoder, to its end.
    fn run_lossy(&mut self, dec: &mut Decoder, mut enc: lossy::Encoder, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
        self.run(dec, &mut |samples| enc.write(samples), cancel, progress)?;
        enc.finish()
    }

    /// `run` into barfoo's FLAC encoder, to its end.
    fn run_flac<W: Write>(&mut self, dec: &mut Decoder, mut enc: FlacEncoder<W>, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
        self.run(dec, &mut |samples| Ok(enc.write_interleaved_left_justified(samples)?), cancel, progress)?;
        enc.finish()?;
        Ok(())
    }
}

/// What the companion app's phone output gets when a track isn't sent as it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StreamKind {
    /// LAME VBR V4 (about 165 kbps).
    Mp3V4,
    /// FLAC, 16-bit stereo at 44.1 or 48 kHz (or the source's rate when lower).
    Flac16,
}

impl StreamKind {
    pub fn ext(self) -> &'static str {
        match self {
            StreamKind::Mp3V4 => "mp3",
            StreamKind::Flac16 => "flac",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            StreamKind::Mp3V4 => "audio/mpeg",
            StreamKind::Flac16 => "audio/flac",
        }
    }

    /// The rate sent for a source rate: above 48 kHz comes down to 44.1 or 48 kHz, by family.
    fn rate(source: u32) -> Option<u32> {
        (source > 48000).then(|| if source % 44100 == 0 { 44100 } else { 48000 })
    }

    fn settings(self, fmt: &PcmFormat) -> Settings {
        let (codec, quality) = match self {
            StreamKind::Mp3V4 => (Codec::Mp3, 5), // quality 5 is -V 4
            StreamKind::Flac16 => (Codec::Flac, 5),
        };
        let rate = Self::rate(fmt.rate);
        Settings {
            codec, quality, hybrid: None, precision: 28, bits: Some(16), rate, layout: Some(1), foobar_downmix: false, folder: None,
            pattern: String::new(), overwrite: false, input_gain: InputGain::Off, prevent_clipping: true,
            scan_output: OutputScan::Off, threads: None,
        }
    }

    /// What the track becomes, for the status line: "FLAC | 48 kHz | 16 bit | stereo".
    pub fn describe(self, t: &Track) -> String {
        let rate = Self::rate(t.rate).unwrap_or(t.rate);
        match self {
            StreamKind::Mp3V4 => format!("MP3 (LAME V4) | {} kHz | stereo", rate as f64 / 1000.0),
            StreamKind::Flac16 => format!("FLAC | {} kHz | 16 bit | stereo", rate as f64 / 1000.0),
        }
    }
}

/// A track's decoder, `start` seconds in, and the pump that makes of it what `kind` streams.
fn stream_source(t: &Track, start: f64, kind: StreamKind) -> Result<(Decoder, Pump)> {
    let mut dec = Decoder::open(&t.path, t.subtrack)?;
    dec.set_range(t.start, t.end)?;
    let fmt = dec.fmt.clone();
    let p = plan(&fmt, &kind.settings(&fmt));
    let mut pump = Pump::new(&fmt, &p, matrix(&fmt.chmap, &p.layout))?;
    pump.begin(&mut dec, start)?;
    Ok((dec, pump))
}

/// Encode a track from `start` seconds on into `out`, as it is made: for streaming to the
/// companion app. Ends when the track does, or with an error once `out` stops taking data.
pub fn stream(t: &Track, start: f64, kind: StreamKind, out: &mut dyn Write) -> Result<()> {
    let (mut dec, mut pump) = stream_source(t, start, kind)?;
    if kind == StreamKind::Flac16 {
        // Encoded here, each block sent as it is made. When the listener goes away, writing
        // fails and that ends it.
        let enc = FlacEncoder::new(out, flac_config(&pump, 5, &Fields::new()))?;
        return pump.run_flac(&mut dec, enc, &AtomicBool::new(false), &|_| {});
    }
    // LAME, in this process too: each frame is sent as it is made.
    let spec = lossy_spec(Codec::Mp3, 5, pump.out_ch).unwrap();
    let enc = lossy::Encoder::to_stream(spec, pump.out_ch, channel_mask(&pump.layout), pump.rate, out)?;
    pump.run_lossy(&mut dec, enc, &AtomicBool::new(false), &|_| {})
}

/// Write the pump's audio to the file `tmp` as FLAC.
fn encode_flac(dec: &mut Decoder, pump: &mut Pump, quality: usize, labels: Labels, tmp: &Path, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
    let file = std::fs::File::create(tmp).with_context(|| format!("create {}", tmp.display()))?;
    let mut config = flac_config(pump, quality, labels.fields);
    config.pictures = labels.pictures.iter().map(for_flac).collect();
    // Room to edit tags in place, as much as the `flac` program leaves.
    config.padding = Some(8192);
    let enc = FlacEncoder::new_seekable(std::io::BufWriter::with_capacity(1 << 20, file), config)?;
    pump.run_flac(dec, enc, cancel, progress)
}

/// Write the pump's audio to the file `tmp` as FLAC in Matroska.
fn encode_mka(dec: &mut Decoder, pump: &mut Pump, quality: usize, labels: Labels, tmp: &Path, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
    let file = std::fs::File::create(tmp).with_context(|| format!("create {}", tmp.display()))?;
    let tags = tags::ffmpeg_pairs(labels.fields);
    let mut out = mka::FromFlac::new(std::io::BufWriter::with_capacity(1 << 20, file), &tags, labels.pictures);
    let mut config = flac_config(pump, quality, &Fields::new());
    config.padding = None;
    pump.run_flac(dec, FlacEncoder::new_seekable(&mut out, config)?, cancel, progress)?;
    out.finish()?;
    Ok(())
}

/// Write the pump's audio to the file `tmp` as MP3 or AAC, with the tags.
fn encode_lossy(dec: &mut Decoder, pump: &mut Pump, spec: lossy::Spec, labels: Labels, tmp: &Path, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
    // Channels that no mask describes are those that FLAC takes them for. FFmpeg's usual ones for three and four are others, one of them a
    // low-frequency channel, of which AAC keeps next to nothing.
    let mask = match channel_mask(&pump.layout) {
        0 => channel_mask(&crate::speakers::named(&vec![-1; pump.out_ch])),
        mask => mask,
    };
    let enc = lossy::Encoder::to_file(spec, pump.out_ch, mask, pump.rate, &tags::ffmpeg_pairs(labels.fields), labels.pictures, tmp)?;
    pump.run_lossy(dec, enc, cancel, progress)
}

fn encode_wavpack(dec: &mut Decoder, pump: &mut Pump, s: &Settings, labels: Labels, tmp: &Path, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
    let file = std::fs::File::create(tmp).with_context(|| format!("create {}", tmp.display()))?;
    let bits = if !pump.float && s.bits.is_none() && dec.is_wavpack_8bit() { 8 } else { pump.bits };
    // One or two channels without speakers (a plain WAV) are mono and stereo, as the `wavpack`
    // program takes them: other players refuse unnamed ones.
    let layout = match pump.layout[..] {
        [-1] => &[2][..],
        [-1, -1] => &[0, 1],
        _ => &pump.layout,
    };
    let mut enc = crate::wavpack::Encoder::new(file, layout, channel_mask(layout), bits, pump.rate, s.quality)?;
    if let Some(h) = s.hybrid {
        let exact = correction(tmp);
        let exact = h.correction.then(|| std::fs::File::create(&exact).with_context(|| format!("create {}", exact.display()))).transpose()?;
        enc = enc.hybrid(h.kbps * layout.len() as u32 / 2, exact);
    }
    pump.run(dec, &mut |samples| enc.write(samples), cancel, progress)?;
    enc.finish()?;
    tag_wavpack(labels, tmp)
}

/// The correction file that goes with a .wv file.
fn correction(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("c");
    name.into()
}

fn tag_wavpack(labels: Labels, tmp: &Path) -> Result<()> {
    let path = tmp.to_str().context("invalid output path")?;
    let tags: Fields = tags::writable_fields(labels.fields).map(|(k, v)| (k.clone(), v.clone())).collect();
    if !tags.is_empty() {
        tags::write_wavpack(path, &Fields::new(), &tags)?;
    }
    if !labels.pictures.is_empty() {
        tags::add_wavpack_pictures(path, labels.pictures)?;
    }
    Ok(())
}

/// What a new file is told of its music.
#[derive(Clone, Copy)]
struct Labels<'a> {
    fields: &'a Fields,
    pictures: &'a [Picture],
}

/// The pictures in a track's file that go along to one of `codec`, and what is to be said of those that don't.
fn pictures_of(t: &Track, codec: Codec) -> (Vec<Picture>, Option<String>) {
    /// What a block of FLAC's metadata holds, less what is said of the picture. None larger is a cover.
    const MOST: usize = (1 << 24) - (1 << 12);
    if crate::metabase::is_iso(&t.path) || crate::bluray::is_bluray(&t.path) {
        return Default::default();
    }
    let mut all = match tags::pictures(&t.path) {
        Ok(all) => all,
        Err(e) => return (Vec::new(), Some(format!("without the pictures: {e:#}"))),
    };
    let there = all.len();
    let mut kinds = HashSet::new();
    all.retain_mut(|p| {
        p.mime = crate::demux::names::mime_of(&p.mime, &p.data);
        // No format has more kinds, and WavPack only one picture of each.
        if p.kind > 20 {
            p.kind = 0;
        }
        !p.data.is_empty() && p.data.len() + p.description.len() + p.mime.len() <= MOST && (codec != Codec::WavPack || kinds.insert(p.kind))
    });
    let left = there - all.len();
    let note = (left > 0).then(|| format!("without {left} of {there} pictures, which {} can't hold", codec.ext().to_uppercase()));
    (all, note)
}

fn for_flac(p: &Picture) -> crate::flac::Picture {
    let (width, height, depth) = size_of_picture(&p.data).unwrap_or_default();
    // FLAC has strict rules for the two kinds of icons.
    let kind = if matches!(p.kind, 1 | 2) { 0 } else { p.kind };
    let mime = if p.mime.bytes().all(|b| (0x20..0x7f).contains(&b)) { p.mime.clone() } else { String::new() };
    crate::flac::Picture { picture_type: kind.into(), mime_type: mime, description: p.description.clone(), width, height, depth, colors: 0, data: p.data.clone() }
}

/// Width, height and bits of a dot in a PNG or JPEG.
fn size_of_picture(d: &[u8]) -> Option<(u32, u32, u32)> {
    let be = |at: usize, n: usize| Some(d.get(at..at + n)?.iter().fold(0u32, |all, b| all << 8 | u32::from(*b)));
    if d.starts_with(b"\x89PNG\r\n\x1a\n") {
        let samples = match d.get(25)? {
            // One with a palette, whose colours have eight bits each.
            3 => return Some((be(16, 4)?, be(20, 4)?, 24)),
            2 => 3,
            4 => 2,
            6 => 4,
            _ => 1,
        };
        return Some((be(16, 4)?, be(20, 4)?, u32::from(*d.get(24)?) * samples));
    }
    let mut at = 2;
    while d.starts_with(&[0xff, 0xd8]) && *d.get(at)? == 0xff {
        match *d.get(at + 1)? {
            0xff => at += 1,
            // The frame's header; three numbers in between are other things.
            0xc0..=0xcf if !matches!(d[at + 1], 0xc4 | 0xc8 | 0xcc) => return Some((be(at + 7, 2)?, be(at + 5, 2)?, be(at + 4, 1)? * be(at + 9, 1)?)),
            _ => at += 2 + be(at + 2, 2)? as usize,
        }
    }
    None
}

/// Whether the settings leave the audio as it is.
fn unchanged(s: &Settings) -> bool {
    s.hybrid.is_none() && s.bits.is_none() && s.rate.is_none() && s.layout.is_none() && s.input_gain == InputGain::Off
}

/// Write a track's DSD to the file `tmp` as DSD in WavPack. `progress` gets the seconds done.
fn encode_dsd(dsd: &mut crate::dsdsrc::Dsd, s: &Settings, labels: Labels, tmp: &Path, cancel: &AtomicBool, progress: &dyn Fn(f64)) -> Result<()> {
    let file = std::fs::File::create(tmp).with_context(|| format!("create {}", tmp.display()))?;
    let layout = match dsd.chmap[..] {
        [-1] => vec![2],
        [-1, -1] => vec![0, 1],
        _ => dsd.chmap.clone(),
    };
    // The modes above Normal use the filter; WavPack has only these two for DSD.
    let mut enc = crate::wavpack::DsdEncoder::new(file, &layout, channel_mask(&layout), dsd.rate, s.quality >= 2)?;
    let mut done = 0;
    while let Some(data) = dsd.next()? {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        enc.write(&data)?;
        done += data.len() / dsd.channels;
        progress(done as f64 / dsd.rate as f64);
    }
    enc.finish()?;
    tag_wavpack(labels, tmp)
}

/// What a path is called in the set of those taken: where two that differ only in their letters' case are one file
/// they have one name here.
fn as_taken(path: &Path) -> PathBuf {
    if cfg!(any(windows, target_os = "macos")) { path.to_string_lossy().to_lowercase().into() } else { path.to_owned() }
}

/// What tells a file from all others, whatever it is called.
#[cfg(unix)]
fn file_number(m: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}

/// A file that is being written, and perhaps its correction file: both go if they aren't moved into place.
struct Part {
    path: PathBuf,
    exact: bool,
}

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if self.exact {
            let _ = std::fs::remove_file(correction(&self.path));
        }
    }
}

/// The files a conversion's tracks must leave alone.
#[derive(Default)]
struct Taken {
    /// Outputs of its tracks so far (`as_taken`): two whose names come out the same must not write one file.
    outputs: std::sync::Mutex<HashSet<PathBuf>>,
    /// The files it has made (`file_number`): a folder may take two names that differ only in their letters' case for one.
    #[cfg(unix)]
    made: std::sync::Mutex<HashSet<(u64, u64)>>,
    /// What its tracks are read from, and the same without links, found when a file is there that would be replaced.
    from: HashSet<String>,
    sources: std::sync::OnceLock<HashSet<PathBuf>>,
    /// The same as numbers, as a path without links keeps the capitals it was given.
    #[cfg(unix)]
    source_numbers: std::sync::OnceLock<HashSet<(u64, u64)>>,
    /// Folders made for its outputs.
    folders: std::sync::Mutex<HashSet<PathBuf>>,
}

impl Taken {
    fn new(tracks: &[Track]) -> Self {
        Taken { from: tracks.iter().map(|t| t.path.clone()).collect(), ..Default::default() }
    }

    /// Whether a track is read from this file, named without links.
    fn is_source(&self, there: &Path) -> bool {
        #[cfg(unix)]
        if std::fs::metadata(there).is_ok_and(|m| {
            self.source_numbers.get_or_init(|| self.from.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| file_number(&m)).collect()).contains(&file_number(&m))
        }) {
            return true;
        }
        self.sources.get_or_init(|| self.from.iter().filter_map(|p| Path::new(p).canonicalize().ok()).collect()).contains(there)
    }

    fn make_folder(&self, dir: &Path) -> Result<()> {
        if dir.is_dir() {
            return Ok(());
        }
        self.folders.lock().unwrap().extend(dir.ancestors().take_while(|d| !d.exists()).map(Path::to_path_buf));
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))
    }

    /// Once no track is written any more: takes away those folders in which nothing is.
    fn remove_empty_folders(&self) {
        let mut folders: Vec<PathBuf> = self.folders.lock().unwrap().drain().collect();
        folders.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for dir in folders {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// How often a track's progress is told of: often enough to measure the threads by it, not so often that they wait for each other.
const TELL_EVERY: Duration = Duration::from_millis(10);

/// Convert one track. Returns the output file and any notes. An output that is `taken` is not written.
fn convert(t: &Track, s: &Settings, taken: &Taken, cancel: &AtomicBool, progress: &dyn Fn(f64)) -> Result<(PathBuf, String)> {
    let mut fields = tags::fields(t);
    let reported = crate::errlog::reported_here();
    let out = output_path(t, &fields, s);
    // A file on a share has no such path, nor has an output that isn't there yet.
    if let Ok(there) = out.canonicalize() {
        if Path::new(&t.path).canonicalize().is_ok_and(|s| s == there) {
            bail!("the output would replace the source file");
        }
        if taken.is_source(&there) {
            bail!("{} is the source of another track in this conversion (skipped)", out.display());
        }
    }
    if !taken.outputs.lock().unwrap().insert(as_taken(&out)) {
        bail!("{} is another track's output in this conversion too (skipped)", out.display());
    }
    let wavpack = s.codec == Codec::WavPack;
    let exact = wavpack && s.hybrid.is_some_and(|h| h.correction);
    let free = || {
        for file in [Some(out.clone()), exact.then(|| correction(&out))].into_iter().flatten() {
            if !s.overwrite && file.exists() {
                bail!("{} already exists (skipped)", file.display());
            }
        }
        Ok(())
    };
    free()?;
    let dir = out.parent().context("no output folder")?;
    taken.make_folder(dir)?;
    // Numbered, so that no two conversions running at once ever write the same one, also not in two programs.
    static PART: AtomicUsize = AtomicUsize::new(0);
    let part = format!("{}-{}", std::process::id(), PART.fetch_add(1, Ordering::Relaxed));
    let tmp = dir.join(format!(".{}.barfoo-part{part}.{}", out.file_stem().unwrap_or_default().to_string_lossy(), s.codec.ext()));
    let part = Part { path: tmp.clone(), exact };

    // One tag that such a file can't have is no reason to refuse the track.
    let mut lost = Vec::new();
    fields.retain(|k, v| {
        let fits = tags::TECHNICAL.contains(&k.as_str()) || v.is_empty() || match s.codec {
            Codec::Flac => tags::fits_vorbis(k, v),
            Codec::WavPack => tags::fits_ape(k),
            Codec::Mp3 | Codec::Aac | Codec::Mka | Codec::Original => true,
        };
        if !fits {
            lost.push(k.clone());
        }
        fits
    });
    let lost = (!lost.is_empty()).then(|| format!("without the tags that {} can't hold: {}", s.codec.ext().to_uppercase(), lost.join(", ")));

    let (pictures, unpictured) = pictures_of(t, s.codec);

    let duration = crew::seconds(t).max(0.001);
    let last = std::cell::Cell::new(None::<Instant>);
    let report = |seconds: f64| {
        if last.get().is_none_or(|l| l.elapsed() >= TELL_EVERY) {
            progress((seconds / duration).min(1.0));
            last.set(Some(Instant::now()));
        }
    };
    let place = |made: Result<()>| -> Result<()> {
        made?;
        let (from, to) = (correction(&part.path), correction(&out));
        // On the disk before it takes the place of what is there. Without that it would only take time: an album of short songs twice as much.
        if out.exists() || exact && to.exists() {
            for file in [Some(&part.path), exact.then_some(&from)].into_iter().flatten() {
                std::fs::File::options().write(true).open(file).and_then(|f| f.sync_all()).with_context(|| format!("write {}", file.display()))?;
            }
        }
        // One at a time, as another conversion may have put one there meanwhile.
        static PLACING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let placing = PLACING.lock().unwrap_or_else(|e| e.into_inner());
        free()?;
        #[cfg(unix)]
        if std::fs::metadata(&out).is_ok_and(|m| taken.made.lock().unwrap().contains(&file_number(&m))) {
            bail!("{} is another track's output in this conversion too, as this folder doesn't tell capitals from small letters (skipped)", out.display());
        }
        let replaced = wavpack && out.exists();
        let put = |from: &Path, to: &Path| std::fs::rename(from, to).with_context(|| format!("move into place: {}", to.display()));
        // The correction file first: the other one is good without it, but not the other way round. The old one is kept till both are there.
        let old = (exact && to.exists()).then(|| tags::beside(&to, "wvc"));
        if let Some(old) = &old {
            put(&to, old)?;
        }
        let done = if exact { put(&from, &to) } else { Ok(()) }.and_then(|_| put(&part.path, &out));
        let _ = match (old, done.is_ok()) {
            (Some(old), true) => std::fs::remove_file(old),
            (Some(old), false) => std::fs::rename(old, &to),
            (None, false) if exact => std::fs::remove_file(&to),
            // That of the file that was there, only now that it is gone.
            (None, true) if replaced && !exact => std::fs::remove_file(&to),
            _ => Ok(()),
        };
        #[cfg(unix)]
        if let (Ok(()), Ok(m)) = (&done, std::fs::metadata(&out)) {
            taken.made.lock().unwrap().insert(file_number(&m));
        }
        drop(placing);
        done?;
        progress(1.0);
        Ok(())
    };
    // What was wrong with the source is in the problem log, but the file made of it is told of here.
    let damage = || (crate::errlog::reported_here() > reported).then(|| "the source is damaged or incomplete, see the problem log".to_string());
    if wavpack && unchanged(s) {
        if let Some(mut dsd) = crate::dsdsrc::Dsd::open(t)? {
            taken.make_folder(dir)?;
            place(encode_dsd(&mut dsd, s, Labels { fields: &fields, pictures: &pictures }, &tmp, cancel, &report))?;
            // What was damaged is told of at the end of it.
            drop(dsd);
            return Ok((out, ["kept as DSD".to_string()].into_iter().chain(lost).chain(unpictured).chain(damage()).collect::<Vec<_>>().join("; ")));
        }
    }

    // Tags kept for a file that was replaced would hide the new one's.
    let forget = |notes: &mut Vec<String>| {
        if let Err(e) = crate::metabase::forget(&out.to_string_lossy()) {
            notes.push(format!("old tags in barfoo.xml not removed: {e:#}"));
        }
    };
    if s.codec == Codec::Original {
        let mut said = String::new();
        taken.make_folder(dir)?;
        let made = crate::original::copy(t, &tmp, &tags::ffmpeg_pairs(&fields), &pictures, cancel, &report);
        place(made.map(|s| said = s))?;
        let mut notes = vec![said];
        forget(&mut notes);
        return Ok((out, notes.into_iter().chain(lost).chain(unpictured).chain(damage()).collect::<Vec<_>>().join("; ")));
    }

    let gain = match s.input_gain {
        InputGain::Off => None,
        g => crate::rg::factor(&fields, g == InputGain::Album, s.prevent_clipping),
    };
    // What is turned down is so while there is room above full scale, where the decoder can.
    let early = gain.as_ref().map(|(factor, _)| *factor).filter(|f| *f < 1.0);
    let mut dec = Decoder::open_for_conversion(&t.path, t.subtrack, s.precision, early)?;
    let p = plan(&dec.fmt, s);
    if dec.is_from_dsd() && p.rate != dec.fmt.rate {
        // Straight to the rate wanted, not to 176.4 kHz first.
        dec = Decoder::open_dsd_at(&t.path, t.subtrack, p.rate, p.precision)?;
    }
    dec.set_range(t.start, t.end)?;
    let fmt = dec.fmt.clone();
    let mut mix = match s.foobar_downmix {
        // foobar2000's own table where it has one (stereo, mono), its manner elsewhere.
        true => foobar_matrix(&fmt.chmap, &p.layout).unwrap_or_else(|| fold(&fmt.chmap, &p.layout, true)),
        false => matrix(&fmt.chmap, &p.layout),
    };
    // ReplayGain from the source's tags, folded into the mix unless the decoder applies it: any gain sends the audio through
    // the float path (dithered, clipping counted), and drops the source's ReplayGain tags below,
    // which no longer describe it.
    let gain_note = match s.input_gain {
        InputGain::Off => None,
        _ => Some(match gain {
            Some((factor, note)) => {
                if factor != 1.0 && !dec.has_gain() {
                    mix.iter_mut().flatten().for_each(|w| *w *= factor);
                }
                format!("applied {note}")
            }
            None => "no ReplayGain tags: level left as it is".to_string(),
        }),
    };
    let mut pump = Pump::new(&fmt, &p, mix)?;
    pump.float |= dec.has_gain();
    pump.begin(&mut dec, 0.0)?;
    // Loudness measured on the original no longer applies once the audio is changed.
    if pump.float {
        fields.retain(|k, _| !k.starts_with("replaygain_"));
    }
    let report = |done: u64| report(done as f64 / fmt.rate as f64);
    // Again: another conversion that came to its end meanwhile has taken it away if nothing was in it yet.
    taken.make_folder(dir)?;
    let made = match (s.codec, lossy_spec(s.codec, s.quality, pump.out_ch)) {
        (Codec::Flac, _) => encode_flac(&mut dec, &mut pump, s.quality, Labels { fields: &fields, pictures: &pictures }, &tmp, cancel, &report),
        (Codec::Mka, _) => encode_mka(&mut dec, &mut pump, s.quality, Labels { fields: &fields, pictures: &pictures }, &tmp, cancel, &report),
        (_, Some(spec)) => encode_lossy(&mut dec, &mut pump, spec, Labels { fields: &fields, pictures: &pictures }, &tmp, cancel, &report),
        _ => encode_wavpack(&mut dec, &mut pump, s, Labels { fields: &fields, pictures: &pictures }, &tmp, cancel, &report),
    };
    place(made)?;
    // As above.
    drop(dec);
    let mut notes = p.notes;
    forget(&mut notes);
    notes.extend(gain_note);
    notes.extend(lost);
    notes.extend(unpictured);
    notes.extend(damage());
    if pump.q.clipped > 0 {
        notes.push(format!("{} samples clipped", pump.q.clipped));
    }
    Ok((out, notes.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converter_soxr_fills_the_tail_and_preserves_channels() {
        let ch = 6;
        for (from, to, bits) in [(96_000, 44_100, 16), (96_000, 44_100, 20), (96_000, 44_100, 24),
                                 (96_000, 44_100, 28), (44_100, 192_000, 32)] {
            let mut direct = crate::soxr::Stream::double(ch, from, to, bits).unwrap();
            let mut samples = vec![0.0; 12345 * ch];
            for (i, frame) in samples.chunks_exact_mut(ch).enumerate() {
                frame[2] = (i as i32).wrapping_mul(979_797_979) as f64 / 2147483648.;
            }
            let mut got = Vec::new();
            for part in samples.chunks(431 * ch) {
                got.extend(direct.run(Some(part)).unwrap());
            }
            got.extend(direct.run(None).unwrap());
            assert_eq!(got.len(), (12345.0 * to as f64 / from as f64).round() as usize * ch);
            assert!(got.iter().any(|&x| x != 0.0));
            assert!(got.iter().enumerate().all(|(i, &v)| i % ch == 2 || v == 0.0));
        }
    }

    /// Speakers above that aren't there go to others above, or to those below them.
    #[test]
    fn heights_are_folded_down() {
        let all = [0, 1, 2, 3, 4, 5, 9, 10, 12, 14, 15, 17];
        let to = |output: &[i32], id: i32| {
            let m = matrix(&all, output);
            let i = all.iter().position(|a| *a == id).unwrap();
            output.iter().zip(&m).filter(|(_, row)| row[i] > 0.0).map(|(o, _)| *o).collect::<Vec<_>>()
        };
        let (eight, six, two) = (LAYOUTS[4].1, LAYOUTS[3].1, LAYOUTS[1].1);
        for (id, down, stereo) in [(12, 0, 0), (14, 1, 1), (15, 4, 0), (17, 5, 1)] {
            assert_eq!((to(eight, id), to(six, id), to(two, id)), (vec![down], vec![down], vec![stereo]));
        }
        assert_eq!(to(&[0, 1, 2, 3, 4, 5, 12, 14], 17), [14]);
    }

    #[test]
    fn preserve_unlabelled_channels() {
        for layout in [&[-1][..], &[-1, -1], &[0, 1, -1, -1, 4, 5]] {
            let expected: Vec<_> = (0..layout.len()).map(Some).collect();
            for foobar in [false, true] {
                let mix = fold(layout, &source_layout(layout), foobar);
                assert_eq!(as_permutation(&mix).unwrap(), expected);
            }
        }
    }

    #[test]
    fn downmix() {
        let h = std::f64::consts::FRAC_1_SQRT_2;
        // 7.1 to 5.1: side and back surrounds merge at -3 dB each.
        let m = matrix(LAYOUTS[4].1, LAYOUTS[3].1);
        assert_eq!(m[4][4], h);
        assert_eq!(m[4][6], h);
        assert_eq!(m[2][2], 1.0);
        // 5.1 to stereo: ITU coefficients normalised by 1 + 2/sqrt(2); LFE dropped.
        let m = matrix(LAYOUTS[3].1, LAYOUTS[1].1);
        let n = 1.0 + 2.0 * h;
        assert!((m[0][0] - 1.0 / n).abs() < 1e-12 && (m[0][2] - h / n).abs() < 1e-12 && (m[0][4] - h / n).abs() < 1e-12);
        assert_eq!(m[0][3], 0.0);
        // 5.1 (side) to 5.1 (back) and stereo to 5.1 only move channels.
        assert!(as_permutation(&matrix(&[0, 1, 2, 3, 9, 10], LAYOUTS[3].1)).is_some());
        assert!(as_permutation(&matrix(LAYOUTS[1].1, LAYOUTS[3].1)).is_some());
        // foobar2000's table: 5.1 to stereo sums with LFE at 1.0 and no normalisation.
        let f = foobar_matrix(LAYOUTS[3].1, LAYOUTS[1].1).unwrap();
        assert_eq!(f[0], vec![1.0, 0.0, h, 1.0, h, 0.0]);
        assert!(foobar_matrix(LAYOUTS[1].1, LAYOUTS[1].1).is_none());
        // 5.1 to 4.0: normalised, centre at -3 dB and LFE dropped; foobar2000 manner sums
        // centre and LFE into the fronts unscaled.
        let m = matrix(LAYOUTS[3].1, LAYOUTS[2].1);
        assert!((m[0][0] - 1.0 / (1.0 + h)).abs() < 1e-12 && m[0][3] == 0.0 && m[2][4] == 1.0);
        let f = fold(LAYOUTS[3].1, LAYOUTS[2].1, true);
        assert_eq!(f[0], vec![1.0, 0.0, h, 1.0, 0.0, 0.0]);
        // 7.1 to 4.0: sides and backs merge into the backs either way.
        let f = fold(LAYOUTS[4].1, LAYOUTS[2].1, true);
        assert_eq!((f[2][4], f[2][6]), (h, h));
        // 5.1 to mono has BS.775's shares, those that stereo made mono has, and stereo to mono halves.
        let m = matrix(LAYOUTS[3].1, LAYOUTS[0].1);
        let n = 2.0 + 2.0 * h;
        assert!(m[0].iter().zip([h, h, 1.0, 0.0, 0.5, 0.5]).all(|(w, wanted)| (w - wanted / n).abs() < 1e-12), "{m:?}");
        assert_eq!(matrix(LAYOUTS[1].1, LAYOUTS[0].1), vec![vec![0.5, 0.5]]);
        // Mono feeds both fronts at full level.
        assert_eq!(matrix(&[2], LAYOUTS[1].1), vec![vec![1.0], vec![1.0]]);
    }

    /// FLAC to FLAC with nothing changed: the copy decodes to the same samples, and carries the
    /// same MD5. A stream from part way through has the rest of them.
    #[test]
    fn flac_to_flac_is_bit_perfect() {
        let dir = std::env::temp_dir().join(format!("barfoo-flac-to-flac-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (bits, channels) in [(16u8, 2usize), (24, 2), (24, 6), (32, 1)] {
            let source = dir.join("a.flac");
            let mut x = 1u32;
            let samples: Vec<i32> = (0..50_001 * channels)
                .map(|_| {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    ((x as i32) >> 6) >> (32 - bits) << (32 - bits)
                })
                .collect();
            crate::testing::flac(&source, &samples, 44_100, channels as u32, bits as u32);
            let t = Track { path: source.to_string_lossy().into_owned(), title: "b".into(), duration: 1.13, ..Default::default() };
            let s = Settings { quality: 8, ..settings(&dir.join("out")) };
            let (out, _) = convert(&t, &s, &Default::default(), &AtomicBool::new(false), &|_| {}).unwrap();
            let mut d = Decoder::open(&out.to_string_lossy(), 0).unwrap();
            assert_eq!((d.fmt.bits, d.fmt.channels as usize), (bits, channels));
            let mut got = Vec::new();
            while let Some(c) = d.next().unwrap() {
                got.extend(c.data);
            }
            assert!(got == samples, "{bits} bit, {channels} channels");
            let md5 = |p: &Path| std::fs::read(p).unwrap()[26..42].to_vec();
            assert_eq!(md5(&source), md5(&out));
            if (bits, channels) == (16, 2) {
                let streamed = dir.join("s.flac");
                stream(&t, 0.5, StreamKind::Flac16, &mut std::fs::File::create(&streamed).unwrap()).unwrap();
                let mut d = Decoder::open(&streamed.to_string_lossy(), 0).unwrap();
                let mut got = Vec::new();
                while let Some(c) = d.next().unwrap() {
                    got.extend(c.data);
                }
                assert!(got == samples[22_050 * 2..], "streamed");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// MKA holds the same samples, speakers and tags, plays from anywhere, and leaves nothing else behind.
    #[test]
    fn mka_is_bit_perfect() {
        crate::decode::init();
        let dir = std::env::temp_dir().join(format!("barfoo-mka-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (bits, rate, layout) in [(16u8, 44_100, &[0, 1][..]), (24, 96_000, &[0, 1, 2, 3, 9, 10]), (24, 48_000, &[0, 1, 2, 3, 4, 5, 9, 10]), (24, 192_000, &[0, 1, 4, 5]), (32, 48_000, &[2])] {
            let channels = layout.len();
            let source = dir.join("a.flac");
            let mut x = 1u32;
            let samples: Vec<i32> = (0..150_001 * channels)
                .map(|_| {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    ((x as i32) >> 6) >> (32 - bits) << (32 - bits)
                })
                .collect();
            let mut c = FlacConfig::new(rate, channels as u32, bits as u32);
            c.channel_mask = Some(channel_mask(layout));
            c.streamable_subset = false;
            c.tags = ["TITLE=b", "ARTIST=c", "ALBUM=d", "ALBUMARTIST=e", "TRACKNUMBER=2", "TRACKTOTAL=9", "DISCNUMBER=1", "DATE=1999", "CATALOGNUMBER=x-1"].map(String::from).to_vec();
            let mut e = FlacEncoder::new_seekable(std::fs::File::create(&source).unwrap(), c).unwrap();
            e.write_interleaved_left_justified(&samples).unwrap();
            e.finish().unwrap();
            let t = crate::decode::probe_file(&source.to_string_lossy()).unwrap().remove(0);
            let folder = dir.join("out");
            let s = Settings {
                codec: Codec::Mka, quality: 5, hybrid: None, precision: 28, bits: None, rate: None, layout: None, foobar_downmix: false, folder: Some(folder.clone()),
                pattern: "%title%".into(), overwrite: true, input_gain: InputGain::Off, prevent_clipping: true, scan_output: OutputScan::Off, threads: None,
            };
            let run = || convert(&t, &s, &Default::default(), &AtomicBool::new(false), &|_| {}).unwrap();
            let (out, notes) = run();
            assert_eq!((out.file_name().unwrap().to_str().unwrap(), notes.as_str()), ("b.mka", ""));
            let path = out.to_string_lossy().into_owned();
            let mut d = Decoder::open(&path, 0).unwrap();
            assert_eq!((d.fmt.bits, d.fmt.rate, &d.fmt.chmap[..]), (bits, rate, layout));
            let rest = |d: &mut Decoder| {
                let mut got = Vec::new();
                while let Some(c) = d.next().unwrap() {
                    got.extend(c.data);
                }
                got
            };
            assert!(rest(&mut d) == samples, "{bits} bit, {channels} channels");
            d.seek(0.5).unwrap();
            assert!(rest(&mut d) == samples[rate as usize / 2 * channels..], "from the middle: {bits} bit, {channels} channels");
            let read = tags::read(&path).unwrap();
            let get = |k: &str| read.get(k).map_or("", String::as_str);
            assert_eq!(["title", "artist", "album", "album artist", "tracknumber", "totaltracks", "discnumber", "date", "catalognumber"].map(get), ["b", "c", "d", "e", "2", "9", "1", "1999", "x-1"]);
            // Its tags are edited beside it, and not kept for a file that replaces it.
            let m = crate::decode::probe_file(&path).unwrap().remove(0);
            assert!((m.duration - 150_001.0 / rate as f64).abs() < 0.002, "{}", m.duration);
            tags::write_t(&m, &read, &Fields::from([("title".to_string(), "other".to_string())])).unwrap();
            assert_eq!(tags::read_t(&m).unwrap()["title"], "other");
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2, "the file and barfoo.xml");
            run();
            assert_eq!(tags::read_t(&m).unwrap()["title"], "b");
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn converter_precision_applies_only_when_resampling() {
        let fmt = PcmFormat { rate: 96000, bits: 24, channels: 2, chmap: vec![0, 1], spdif: None };
        let mut settings = StreamKind::Flac16.settings(&fmt);
        settings.bits = None;
        settings.layout = None;
        let input: Vec<_> = (0..19200i32).map(|i| i.wrapping_mul(897_321_123) as f64 / 2147483648.).collect();
        for precision in [16, 32] {
            settings.precision = precision;
            settings.rate = None;
            let unchanged = plan(&fmt, &settings);
            assert!(Pump::new(&fmt, &unchanged, matrix(&fmt.chmap, &unchanged.layout)).unwrap().resampler.is_none());
            settings.rate = Some(44100);
            let output = plan(&fmt, &settings);
            let mut converter = Pump::new(&fmt, &output, matrix(&fmt.chmap, &output.layout)).unwrap().resampler.unwrap();
            let mut reference = crate::soxr::Stream::double(2, 96000, 44100, precision).unwrap();
            let mut got = converter.run(Some(&input)).unwrap();
            got.extend(converter.run(None).unwrap());
            let mut expected = reference.run(Some(&input)).unwrap();
            expected.extend(reference.run(None).unwrap());
            assert_eq!(got.len(), 8820);
            assert!(got == expected, "{precision}-bit");
        }
    }

    fn settings(folder: &Path) -> Settings {
        Settings {
            codec: Codec::Flac, quality: 1, hybrid: None, precision: 28, bits: None, rate: None, layout: None, foobar_downmix: false, folder: Some(folder.into()),
            pattern: "%title%".into(), overwrite: true, input_gain: InputGain::Off, prevent_clipping: true, scan_output: OutputScan::Off, threads: None,
        }
    }

    /// A stereo FLAC of a tone.
    fn tone(path: &Path, rate: u32, frames: usize, hz: f64) {
        let v = |i: usize| ((i as f64 * hz * std::f64::consts::TAU / rate as f64 + 0.3).sin() * 0.5 * 2147483648.0) as i32 & !0xff;
        let samples: Vec<i32> = (0..2 * frames).map(|i| v(i / 2) / (1 + i as i32 % 2) & !0xff).collect();
        crate::testing::flac(path, &samples, rate, 2, 24);
    }

    fn samples(path: &Path) -> Vec<i32> {
        let mut d = Decoder::open(&path.to_string_lossy(), 0).unwrap();
        let mut all = Vec::new();
        while let Some(c) = d.next().unwrap() {
            all.extend(c.data);
        }
        all
    }

    fn to(t: &Track, s: &Settings) -> Result<(PathBuf, String)> {
        convert(t, s, &Default::default(), &AtomicBool::new(false), &|_| {})
    }

    fn of(path: &Path, title: &str) -> Track {
        Track { path: path.to_string_lossy().into_owned(), title: title.into(), ..Default::default() }
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("barfoo-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Music of a kind, a hiss in its last bits.
    fn music(frames: usize, channels: usize, bits: u32) -> Vec<i32> {
        let mut x = 1u32;
        let v = |i: usize, noise: u32| (((i / channels * (1 + i % channels)) as f64 * 0.03).sin() * 1.5e9) as i32 + (noise >> 6) as i32;
        (0..frames * channels)
            .map(|i| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                v(i, x) >> (32 - bits) << (32 - bits)
            })
            .collect()
    }

    /// A WAV of samples at 48 kHz. Without a `mask` its channels have no speakers.
    fn wav(data: &[i32], channels: u16, bits: u16, mask: u32) -> Vec<u8> {
        let width = usize::from(bits / 8);
        let sound: Vec<u8> = data.iter().flat_map(|v| v.to_le_bytes()[4 - width..].to_vec()).collect();
        let (kind, frame) = (if mask == 0 { 1u16 } else { 0xfffe }, channels * bits / 8);
        let mut fmt = [kind.to_le_bytes(), channels.to_le_bytes()].concat();
        fmt.extend([48_000, 48_000 * u32::from(frame)].iter().flat_map(|v| v.to_le_bytes()));
        fmt.extend([frame, bits].iter().flat_map(|v| v.to_le_bytes()));
        if mask != 0 {
            fmt.extend([22, 0, bits as u8, 0]);
            fmt.extend(mask.to_le_bytes());
            fmt.extend([1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
        }
        let size = |n: usize| (n as u32).to_le_bytes();
        [&b"RIFF"[..], &size(20 + fmt.len() + sound.len()), b"WAVEfmt ", &size(fmt.len()), &fmt, b"data", &size(sound.len()), &sound].concat()
    }

    /// What is above full scale, in a lossy file or in floating-point PCM, is there when it is turned down, and the rest is as before.
    #[test]
    fn turned_down_before_it_is_clipped() {
        let dir = folder("turned-down");
        let square: Vec<i32> = (0..96_000).map(|i| if i / 80 % 2 == 0 { 0x7fff_ff00 } else { -0x7fff_ff00 }).collect();
        crate::testing::flac(&dir.join("a.flac"), &square, 48_000, 2, 24);
        let (lossy, _) = to(&of(&dir.join("a.flac"), "a"), &Settings { codec: Codec::Mp3, ..settings(&dir) }).unwrap();
        let loud: Vec<i32> = (0..9_600).map(|i| ((i % 100) as f32 * 0.03 - 1.5).to_bits() as i32).collect();
        let mut floats = wav(&loud, 2, 32, 0);
        floats[20] = 3;
        std::fs::write(dir.join("b.wav"), floats).unwrap();
        for path in [lossy, dir.join("b.wav")] {
            let read = |gain: Option<f64>| {
                let mut d = Decoder::open_for_conversion(&path.to_string_lossy(), 0, 28, gain).unwrap();
                assert_eq!(d.has_gain(), gain.is_some());
                let mut all = Vec::new();
                while let Some(c) = d.next().unwrap() {
                    all.extend(c.data);
                }
                all
            };
            let (whole, half) = (read(None), read(Some(0.5)));
            assert_eq!(whole.len(), half.len());
            assert!(whole.contains(&i32::MAX) && half.iter().any(|v| *v > 1 << 30), "{}", path.display());
            assert!(whole.iter().zip(&half).all(|(w, h)| *w == i32::MAX || *w == i32::MIN || (w / 2).abs_diff(*h) <= 1));
            // A scan finds the peak up there.
            let top = half.iter().map(|v| v.unsigned_abs()).max().unwrap() as f64 / (1u64 << 30) as f64;
            let found = crate::rg::measure(&of(&path, ""), &AtomicBool::new(false), &|_| {}).unwrap().peak;
            assert!(top > 1.0 && (found - top).abs() < 1e-9, "{found} for {top}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Every lossless kind there is a maker for becomes FLAC and WavPack without a sample changed, one missing or one too many, and so does
    /// a file cut into tracks.
    #[test]
    fn round_trips() {
        // In all of these a multiple of eight bytes: to that FFmpeg fills the sound of a W64. And more than eight packets, by which Matroska's
        // rounded times are understood.
        const FRAMES: usize = 60_024;
        let dir = folder("round-trips");
        for (bits, channels, mask) in [(16, 2, 0), (24, 2, 3), (24, 6, 0x3f)] {
            let want = music(FRAMES, channels, bits);
            let first = dir.join(format!("{bits}-{channels}.wav"));
            std::fs::write(&first, wav(&want, channels as u16, bits as u16, mask)).unwrap();
            let mut sources = vec![first.clone()];
            let long = if bits == 16 { "s16" } else { "s32" };
            for (name, how) in [
                ("a.aiff", format!("-c:a pcm_s{bits}be")), ("a.w64", format!("-c:a pcm_s{bits}le")), ("a.tta", "-c:a tta".into()), ("a.m4a", format!("-c:a alac -sample_fmt {long}p")),
                ("a.flac", format!("-c:a flac -sample_fmt {long}")), ("flac.mka", format!("-c:a flac -sample_fmt {long}")), ("pcm.mka", format!("-c:a pcm_s{bits}le")),
                ("wv.mka", format!("-c:a wavpack -sample_fmt {long}p")), ("a.wv", format!("-c:a wavpack -sample_fmt {long}p")), ("a.thd", "-c:a truehd -strict -2 -sample_fmt s32p".into()),
            ] {
                // FFmpeg's encoder writes this many bits there, whatever the source has.
                if name == "a.thd" && bits == 16 {
                    continue;
                }
                let path = dir.join(format!("{bits}-{channels}-{name}"));
                let done = crate::config::tool("ffmpeg").args(["-nostdin", "-v", "error", "-y", "-i"]).arg(&first).args(["-bits_per_raw_sample", &bits.to_string()]).args(how.split(' ')).arg(&path).output().unwrap();
                assert!(done.status.success(), "{name}: {}", String::from_utf8_lossy(&done.stderr));
                sources.push(path);
            }
            for source in &sources {
                let name = source.file_name().unwrap().to_string_lossy().into_owned();
                let chmap = |p: &Path| Decoder::open(&p.to_string_lossy(), 0).unwrap().fmt.chmap.clone();
                for codec in [Codec::Flac, Codec::WavPack] {
                    let s = Settings { codec, ..settings(&dir.join("out")) };
                    let (out, _) = to(&of(source, "whole"), &s).unwrap();
                    let mut got = samples(&out);
                    // TrueHD comes in whole units.
                    if name.ends_with(".thd") {
                        assert!(got.len() >= want.len() && got[want.len()..].iter().all(|v| *v == 0));
                        got.truncate(want.len());
                    }
                    assert!(got == want, "{name} to {codec:?}: {} samples of {}, the first {:?} other", got.len(), want.len(), got.iter().zip(&want).position(|(a, b)| a != b));
                    let listed = &crate::decode::probe_file(&out.to_string_lossy()).unwrap()[0];
                    assert_eq!((listed.bits as u32, listed.channels as usize, listed.rate), (bits, channels, 48_000), "{name} to {codec:?}");
                    if chmap(source)[0] >= 0 {
                        assert_eq!(chmap(&out), chmap(source), "{name} to {codec:?}");
                    }
                    if name.ends_with(".thd") {
                        continue;
                    }
                    let cuts = [0.0, 0.1, 0.333_333, FRAMES as f64 / 48_000.0];
                    let parts: Vec<i32> = cuts.windows(2).flat_map(|w| samples(&to(&Track { start: w[0], end: w[1], ..of(source, "part") }, &s).unwrap().0)).collect();
                    let other = parts.iter().zip(&want).position(|(a, b)| a != b);
                    assert!(parts == want, "{name} in parts to {codec:?}: {} samples of {}, the first {other:?} other", parts.len(), want.len());
                }
            }
        }
        // A lossy file and its correction together, and back.
        for (bits, channels) in [(16, 2), (24, 6)] {
            let (want, first) = (music(FRAMES, channels, bits), dir.join(format!("{bits}-{channels}.wav")));
            let s = Settings { codec: Codec::WavPack, hybrid: Some(Hybrid { kbps: 320, correction: true }), ..settings(&dir.join("hybrid")) };
            let (out, _) = to(&of(&first, "whole"), &s).unwrap();
            assert!(correction(&out).exists() && samples(&out) == want && samples(&to(&of(&out, "again"), &settings(&dir.join("out"))).unwrap().0) == want);
        }
        // DSD stays what it is.
        let data = crate::dsdfile::made::noise(2 * 20_001);
        let source = dir.join("a.dsf");
        std::fs::write(&source, crate::dsdfile::made::dsf(2, 2, 20_001 * 8, &crate::dsdfile::made::blocks(&data, 2))).unwrap();
        let (out, note) = to(&of(&source, "dsd"), &Settings { codec: Codec::WavPack, ..settings(&dir.join("out")) }).unwrap();
        assert_eq!(note, "kept as DSD");
        for path in [&source, &out] {
            let mut dsd = crate::dsdsrc::Dsd::open(&of(path, "")).unwrap().unwrap();
            let mut all = Vec::new();
            while let Some(d) = dsd.next().unwrap() {
                all.extend(d);
            }
            assert!(all == data, "{}", path.display());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A plain WAV says nothing of speakers: its two channels are left and right all the same.
    #[test]
    fn unlabelled_stereo_stays_stereo() {
        let dir = folder("unlabelled");
        let (want, source) = (music(9_600, 2, 16), dir.join("a.wav"));
        std::fs::write(&source, wav(&want, 2, 16, 0)).unwrap();
        for foobar_downmix in [false, true] {
            let s = Settings { layout: Some(1), foobar_downmix, ..settings(&dir.join("out")) };
            assert!(samples(&to(&of(&source, "a"), &s).unwrap().0) == want);
            let four = samples(&to(&of(&source, "b"), &Settings { layout: Some(2), ..s }).unwrap().0);
            assert!(four.chunks(4).zip(want.chunks(2)).all(|(a, b)| a[..2] == *b && a[2..] == [0, 0]));
        }
        let phone = dir.join("phone.flac");
        stream(&of(&source, ""), 0.0, StreamKind::Flac16, &mut std::fs::File::create(&phone).unwrap()).unwrap();
        assert!(samples(&phone) == want);
        // ReplayGain weighs them so, too: none of a low-frequency channel.
        let [plain, named] = [0, 0x3f].map(|mask| {
            std::fs::write(&source, wav(&music(48_000, 6, 16), 6, 16, mask)).unwrap();
            crate::rg::measure(&of(&source, ""), &AtomicBool::new(false), &|_| {}).unwrap()
        });
        assert!(!plain.blocks.is_empty() && plain.blocks == named.blocks);
        // An AAC has to name speakers: three channels aren't stereo with a bass, and the last two of four are at the back.
        let s = Settings { codec: Codec::Aac, ..settings(&dir.join("out")) };
        let speakers = |from: &Path| Decoder::open(&to(&of(from, "c"), &s).unwrap().0.to_string_lossy(), 0).unwrap().fmt.chmap.clone();
        for (channels, want) in [(3, vec![0, 1, 2]), (4, vec![0, 1, 4, 5])] {
            std::fs::write(&source, wav(&music(4_800, channels, 16), channels as u16, 16, 0)).unwrap();
            assert_eq!(speakers(&source), want);
        }
        // Nor does a WavPack file have to name them all.
        let some = dir.join("some.wv");
        let mut e = crate::wavpack::Encoder::new(std::fs::File::create(&some).unwrap(), &[0, 1, -1, -1], 3, 16, 48_000, 0).unwrap();
        e.write(&music(4_800, 4, 16)).unwrap();
        e.finish().unwrap();
        assert_eq!(speakers(&some), [0, 1, 4, 5]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A tag that a format has no name for is left out, not the file. A track of a cue sheet has what is said of the whole album.
    #[test]
    fn tags_go_along() {
        let dir = folder("tags-along");
        let source = dir.join("a.flac");
        let mut config = FlacConfig::new(48_000, 2, 16);
        config.tags = ["TITLE=a", "GENRE=Jazz", "X=1", "ALBUMARTIST=B", "MOOD=calm", "ARTIST=A", "ARTIST=B"].map(String::from).into();
        let mut e = FlacEncoder::new_seekable(std::fs::File::create(&source).unwrap(), config).unwrap();
        e.write_interleaved_left_justified(&music(4_800, 2, 16)).unwrap();
        e.finish().unwrap();
        let s = Settings { codec: Codec::WavPack, ..settings(&dir.join("out")) };
        let read = |p: &Path| tags::read(&p.to_string_lossy()).unwrap();
        let (out, note) = to(&of(&source, ""), &s).unwrap();
        assert_eq!(note, "without the tags that WV can't hold: x");
        let mut want = read(&source);
        assert_eq!(want.remove("x").as_deref(), Some("1"));
        assert_eq!(read(&out), want);
        // An APEv2 name that Vorbis comments can't have.
        tags::write(&source.to_string_lossy(), &Fields::new(), &Fields::from([("x".into(), String::new())])).unwrap();
        let from = dir.join("b.mp3");
        let mut mp3 = tags::fields(&of(&source, ""));
        mp3.insert("st\u{fc}ck".into(), "1".into());
        let made = Settings { codec: Codec::Mp3, ..s.clone() };
        let mut dec = Decoder::open(&source.to_string_lossy(), 0).unwrap();
        let p = plan(&dec.fmt, &made);
        let mut pump = Pump::new(&dec.fmt.clone(), &p, matrix(&[0, 1], &[0, 1])).unwrap();
        encode_lossy(&mut dec, &mut pump, lossy::Spec::Mp3Vbr(4), Labels { fields: &mp3, pictures: &[] }, &from, &AtomicBool::new(false), &|_| {}).unwrap();
        assert_eq!(read(&from).get("st\u{fc}ck").map(String::as_str), Some("1"));
        let (out, note) = to(&of(&from, ""), &settings(&dir.join("out"))).unwrap();
        assert!(note.contains("without the tags that FLAC can't hold: st\u{fc}ck"), "{note}");
        assert_eq!(read(&out).get("mood").map(String::as_str), Some("calm"));
        // Two artists stay two comments, each behind its length.
        assert_eq!(read(&out).get("artist").map(String::as_str), Some("A; B"));
        assert!(std::fs::read(&out).unwrap().windows(24).any(|w| w == b"\x08\0\0\0ARTIST=A\x08\0\0\0ARTIST=B"));
        let part = Track { subtrack: 2, end: 0.05, genre: "Jazz".into(), album_artist: "B".into(), disc: "2".into(), composer: "C".into(), album_gain: "-3.00 dB".into(), ..of(&source, "part") };
        let got = read(&to(&part, &settings(&dir.join("out"))).unwrap().0);
        let of_album = ["genre", "album artist", "discnumber", "composer", "title", "replaygain_album_gain"];
        assert_eq!(of_album.map(|k| got.get(k).map_or("", String::as_str)), ["Jazz", "B", "2", "C", "part", "-3.00 dB"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Pictures go along into every kind of file, with their kinds where that has them.
    #[test]
    fn pictures_go_along() {
        let dir = folder("pictures-along");
        let source = dir.join("a.flac");
        let mut config = FlacConfig::new(48_000, 2, 16);
        let picture = |kind: u8, data: &[u8]| Picture { kind, mime: "image/png".into(), description: "some".into(), data: data.to_vec() };
        let dot = crate::testing::DOT;
        assert_eq!(size_of_picture(&dot), Some((1, 1, 24)));
        assert_eq!(size_of_picture(&[0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xc0, 0, 17, 8, 2, 1, 3, 4, 3]), Some((772, 513, 24)));
        let mut other = dot.to_vec();
        other.push(1);
        config.pictures = [picture(4, &other), picture(3, &dot), picture(3, &other)].iter().map(for_flac).collect();
        let mut e = FlacEncoder::new_seekable(std::fs::File::create(&source).unwrap(), config).unwrap();
        e.write_interleaved_left_justified(&music(48_000, 2, 16)).unwrap();
        e.finish().unwrap();
        let whole = Decoder::open(&source.to_string_lossy(), 0).unwrap().next().unwrap().unwrap().data;
        for (codec, name, want) in [(Codec::Flac, "f", &[4u8, 3, 3][..]), (Codec::WavPack, "w", &[4, 3]), (Codec::Mp3, "m", &[4, 3, 3]), (Codec::Aac, "c", &[3, 0, 0])] {
            let (out, note) = to(&of(&source, name), &Settings { codec, ..settings(&dir.join("out")) }).unwrap();
            let there = tags::pictures(&out.to_string_lossy()).unwrap();
            if codec == Codec::Aac {
                // Only the first is known to be the front.
                assert_eq!((there.len(), &there[0].data[..]), (3, &dot[..]));
            } else {
                assert_eq!(there.iter().map(|p| p.kind).collect::<Vec<_>>(), want, "{name}");
                assert_eq!((&there[0].data[..], &there[1].data[..]), (&other[..], &dot[..]));
            }
            assert_eq!(note.contains("without 1 of 3 pictures"), codec == Codec::WavPack, "{note}");
            assert_eq!(tags::embedded_cover(&out.to_string_lossy()).unwrap().unwrap(), (dot.to_vec(), "png"));
            assert_eq!(tags::read(&out.to_string_lossy()).unwrap().get("title").map(String::as_str), Some(name));
            // And the sound after them is found.
            let mut d = Decoder::open(&out.to_string_lossy(), 0).unwrap();
            let first = d.next().unwrap().unwrap().data;
            assert!(!matches!(codec, Codec::Flac | Codec::WavPack) || first[..2_000] == whole[..2_000]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// No track takes the place of a file that another is read from, whichever comes first.
    #[test]
    fn sources_are_not_replaced() {
        let dir = folder("sources");
        let paths = ["a.flac", "b.flac"].map(|n| dir.join(n));
        for (path, hz) in paths.iter().zip([440.0, 880.0]) {
            tone(path, 44_100, 5_000, hz);
        }
        let before = paths.each_ref().map(|p| std::fs::read(p).unwrap());
        // Each would be called what the other is.
        let tracks = vec![of(&paths[0], "b"), of(&paths[1], "a"), of(&paths[0], "c")];
        let mut results = vec![String::new(); 3];
        for p in spawn(tracks, Settings { threads: Some(1), ..settings(&dir) }, Default::default()) {
            if let Progress::Done(i, r) = p {
                results[i] = r.map_or_else(|e| e, |_| "made".into());
            }
        }
        assert!(results[..2].iter().all(|r| r.contains("source of another track")) && results[2] == "made", "{results:?}");
        assert!(paths.each_ref().map(|p| std::fs::read(p).unwrap()) == before);
        // What fails leaves nothing behind, not even its folder.
        std::fs::write(dir.join("bad.flac"), [0; 5_000]).unwrap();
        let out = dir.join("new");
        let s = Settings { pattern: "%title%/x/%title%".into(), ..settings(&out) };
        let done = |tracks| spawn(tracks, s.clone(), Default::default()).into_iter().filter(|p| matches!(p, Progress::Done(_, Ok(_)))).count();
        assert_eq!((done(vec![of(&dir.join("bad.flac"), "bad")]), out.exists()), (0, false));
        assert_eq!(done(vec![of(&dir.join("bad.flac"), "bad"), of(&paths[0], "good")]), 1);
        assert!(!out.join("bad").exists() && out.join("good/x/good.flac").exists());
        // Nor does one that is stopped.
        for codec in [Codec::Flac, Codec::WavPack, Codec::Mp3, Codec::Aac] {
            let s = Settings { codec, bits: Some(16), hybrid: Some(Hybrid { kbps: 320, correction: true }), ..s.clone() };
            assert!(convert(&of(&paths[0], "stopped"), &s, &Default::default(), &AtomicBool::new(true), &|_| {}).is_err());
            assert_eq!(std::fs::read_dir(out.join("stopped/x")).unwrap().count(), 0, "{codec:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mixes_by_all_ways() {
        let some = [(1, 2), (2, 1), (2, 2), (6, 2), (8, 4), (6, 5), (8, 6), (12, 8), (3, 9)].map(|(from, to)| (from, to, None));
        for (from, to, level) in some.into_iter().chain([(1, 1, Some(1.0)), (2, 2, Some(0.3)), (6, 6, Some(1.7)), (10, 10, Some(0.9))]) {
            let weight = |o: usize, c: usize| match level {
                Some(level) => if o == c { level } else { 0.0 },
                None => if (o + c) % 3 == 0 { 0.0 } else { 0.7 / (1 + o * c) as f64 - 0.2 },
            };
            let mix: Vec<Vec<f64>> = (0..to).map(|o| (0..from).map(|c| weight(o, c)).collect()).collect();
            assert_eq!(Mixer::new(mix.clone(), from).level.is_some(), level.is_some());
            let data: Vec<i32> = (0..from * 50).map(|i| (i as i32).wrapping_mul(1_640_531_527)).collect();
            let mut out = Vec::new();
            for frames in [50, 1, 0, 49] {
                Mixer::new(mix.clone(), from).run(&data[..frames * from], &mut out);
                assert_eq!(out.len(), frames * to);
                for (out, src) in out.chunks(to).zip(data.chunks(from)) {
                    for (o, row) in out.iter().zip(&mix) {
                        assert_eq!(*o, row.iter().zip(src).map(|(w, v)| w * *v as f64).sum::<f64>() / 2147483648.0, "{from} to {to}");
                    }
                }
            }
        }
    }

    /// Tracks of one file are, one after the other, what the whole file becomes.
    #[test]
    fn resampled_tracks_of_a_file_join() {
        let dir = std::env::temp_dir().join(format!("barfoo-joins-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (from, to) in [(44_100, 48_000), (96_000, 44_100), (48_000, 96_000)] {
            let source = dir.join(format!("a{from}.flac"));
            tone(&source, from, 5 * from as usize, 1000.0);
            let s = Settings { rate: Some(to), bits: Some(32), ..settings(&dir.join("out")) };
            let make = |name: &str, start: f64, end: f64| {
                let t = Track { path: source.to_string_lossy().into_owned(), title: name.into(), start, end, duration: 5.0, ..Default::default() };
                samples(&convert(&t, &s, &Default::default(), &AtomicBool::new(false), &|_| {}).unwrap().0)
            };
            let whole = make("whole", 0.0, 0.0);
            assert_eq!(whole.len(), 2 * 5 * to as usize);
            // Also where no frame of the output is, and close to the start and the end.
            for cuts in [vec![2.0], vec![0.02, 1.234_567, 3.0 + 1.0 / from as f64, 4.98]] {
                let times: Vec<f64> = [vec![0.0], cuts, vec![5.0]].concat();
                let joined: Vec<i32> = times.windows(2).flat_map(|w| make("part", w[0], w[1])).collect();
                assert_eq!(joined.len(), whole.len(), "{from} to {to}, {times:?}");
                let most = joined.iter().zip(&whole).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                assert!(most < 64, "{from} to {to}, {times:?}: {most}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Two titles that differ only in their letters' case are one file here: the second isn't written over the first.
    #[cfg(windows)]
    #[test]
    fn names_that_differ_in_case_are_one_file() {
        let dir = std::env::temp_dir().join(format!("barfoo-case-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let taken = Default::default();
        let mut made = Vec::new();
        for (title, hz) in [("Red Äpple", 440.0), ("RED äPPLE", 880.0)] {
            let source = dir.join(format!("{hz}.flac"));
            tone(&source, 44_100, 10_000, hz);
            let t = Track { path: source.to_string_lossy().into_owned(), title: title.into(), duration: 0.2, ..Default::default() };
            made.push(convert(&t, &settings(&dir.join("out")), &taken, &AtomicBool::new(false), &|_| {}));
        }
        assert!(made[1].as_ref().is_err_and(|e| e.to_string().contains("another track's output")));
        assert!(samples(&made[0].as_ref().unwrap().0) == samples(&dir.join("440.flac")));
        assert_eq!(std::fs::read_dir(dir.join("out")).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A fault while a track is converted is that track's: the others get their turn, and the end is told.
    #[test]
    fn faults_are_reported() {
        let dir = std::env::temp_dir().join(format!("barfoo-faults-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("a.flac");
        tone(&source, 44_100, 10_000, 440.0);
        let tracks: Vec<Track> = (0..4).map(|i| Track { path: source.to_string_lossy().into_owned(), title: format!("t{i}"), duration: 0.2, ..Default::default() }).collect();
        for threads in [1, 2] {
            // No such layout.
            let s = Settings { layout: Some(99), threads: Some(threads), ..settings(&dir.join("out")) };
            let (mut failed, mut finished) = (vec![false; 4], false);
            for p in spawn(tracks.clone(), s, Default::default()) {
                assert!(!finished);
                match p {
                    Progress::Done(i, Err(e)) => {
                        assert!(e.contains("barfoo failed"), "{e}");
                        failed[i] = true;
                    }
                    Progress::Done(..) => panic!("converted"),
                    Progress::Finished => finished = true,
                    _ => {}
                }
            }
            assert!(finished && failed.iter().all(|f| *f), "{threads} threads");
        }
        // One within the encoding leaves no part of a file.
        let s = Settings { codec: Codec::WavPack, hybrid: Some(Hybrid { kbps: 320, correction: true }), ..settings(&dir.join("half")) };
        let broken = catch_unwind(AssertUnwindSafe(|| convert(&tracks[0], &s, &Default::default(), &AtomicBool::new(false), &|_| panic!("on purpose"))));
        assert!(broken.is_err());
        assert_eq!(std::fs::read_dir(dir.join("half")).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Two conversions at once: the one that comes second to a name leaves alone what the first has put there. Nothing half done stays behind.
    #[test]
    fn the_first_of_two_conversions_stays() {
        let dir = folder("two-at-once");
        let source = dir.join("a.wav");
        std::fs::write(&source, wav(&music(48_000, 2, 16), 2, 16, 3)).unwrap();
        let hybrid = Some(Hybrid { kbps: 320, correction: true });
        for (codec, hybrid, name) in [(Codec::Flac, None, "a.flac"), (Codec::Mp3, None, "a.mp3"), (Codec::WavPack, None, "a.wv"), (Codec::WavPack, hybrid, "a.wvc")] {
            let s = Settings { codec, hybrid, overwrite: false, folder: Some(dir.join("out")), pattern: "a".into(), ..settings(&dir) };
            let there = dir.join("out").join(name);
            let meanwhile = |_| std::fs::write(&there, "the first").unwrap();
            let refused = convert(&of(&source, "a"), &s, &Default::default(), &AtomicBool::new(false), &meanwhile).unwrap_err();
            assert!(refused.to_string().contains("already exists"), "{refused}");
            assert_eq!(std::fs::read_to_string(&there).unwrap(), "the first");
            assert_eq!(std::fs::read_dir(dir.join("out")).unwrap().count(), 1, "{name}");
            std::fs::remove_dir_all(dir.join("out")).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A source that ends before it says is converted as far as it goes, and that is said.
    #[test]
    fn a_short_source_is_told_of() {
        let dir = folder("short-source");
        let source = dir.join("a.flac");
        crate::testing::flac(&source, &music(48_000 * 4, 2, 16), 48_000, 2, 16);
        let whole = std::fs::read(&source).unwrap();
        for (codec, len, note) in [(Codec::Flac, whole.len(), false), (Codec::Flac, whole.len() / 2, true), (Codec::Aac, whole.len() / 2, true)] {
            std::fs::write(&source, &whole[..len]).unwrap();
            let (out, said) = to(&of(&source, "short"), &Settings { codec, ..settings(&dir.join("out")) }).unwrap();
            assert_eq!(said.contains("damaged or incomplete"), note, "{said:?}");
            assert!(samples(&out).len() > 100_000);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The correction file of a WavPack file that is replaced goes once the new one is there, not before.
    #[test]
    fn old_corrections_go_last() {
        let dir = std::env::temp_dir().join(format!("barfoo-old-wvc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("a.flac");
        tone(&source, 44_100, 10_000, 440.0);
        let t = Track { path: source.to_string_lossy().into_owned(), title: "t".into(), duration: 0.2, ..Default::default() };
        let s = Settings { codec: Codec::WavPack, overwrite: true, ..settings(&dir.join("out")) };
        let make = || convert(&t, &s, &Default::default(), &AtomicBool::new(false), &|_| {});
        let out = make().unwrap().0;
        let old = correction(&out);
        // A folder can't be replaced by a file.
        std::fs::remove_file(&out).unwrap();
        std::fs::create_dir(&out).unwrap();
        std::fs::write(&old, b"old").unwrap();
        assert!(make().is_err() && old.exists());
        assert_eq!(std::fs::read_dir(dir.join("out")).unwrap().count(), 2);
        std::fs::remove_dir(&out).unwrap();
        std::fs::write(&out, b"old").unwrap();
        make().unwrap();
        assert!(!old.exists());
        // One with a correction file of its own: both are replaced, or neither.
        let s = Settings { hybrid: Some(Hybrid { kbps: 320, correction: true }), ..s };
        let make = || convert(&t, &s, &Default::default(), &AtomicBool::new(false), &|_| {});
        for there in [true, false] {
            std::fs::remove_file(&out).unwrap();
            std::fs::create_dir(&out).unwrap();
            if there { std::fs::write(&old, b"old").unwrap() } else { std::fs::remove_file(&old).unwrap() }
            assert!(make().is_err());
            assert_eq!(std::fs::read(&old).ok().as_deref(), there.then_some(&b"old"[..]));
            assert_eq!(std::fs::read_dir(dir.join("out")).unwrap().count(), 1 + usize::from(there));
            std::fs::remove_dir(&out).unwrap();
            make().unwrap();
            assert!(std::fs::metadata(&old).unwrap().len() > 100);
            assert_eq!(std::fs::read_dir(dir.join("out")).unwrap().count(), 2);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// MP3 (LAME) and AAC through libavcodec: files that hold the tags and the
    /// source's length, and the phone's MP3 stream from a position.
    #[test]
    fn mp3_and_aac_through_ffmpeg() {
        crate::avcodec::init();
        let dir = std::env::temp_dir().join(format!("barfoo-lossy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("a.flac");
        let frames = 110_250usize;
        let samples: Vec<i32> = (0..frames)
            .flat_map(|i| {
                let t = i as f64 / 44_100.0;
                let v = |f: f64| (((t * f * std::f64::consts::TAU).sin() * 0.4 * 32768.0) as i32) << 16;
                [v(440.0), v(1000.0)]
            })
            .collect();
        crate::testing::flac(&source, &samples, 44_100, 2, 16);
        let t = Track { path: source.to_string_lossy().into_owned(), title: "b".into(), artist: "c".into(), duration: 2.5, ..Default::default() };
        let decoded = |p: &Path| {
            let mut d = Decoder::open(&p.to_string_lossy(), 0).unwrap();
            let mut got = Vec::new();
            while let Some(c) = d.next().unwrap() {
                got.extend(c.data);
            }
            (d.fmt.rate, d.fmt.channels as usize, got)
        };
        // The level of the left channel's 440 Hz tone, to tell the audio from silence or noise.
        let level = |data: &[i32]| (data.iter().step_by(2).map(|&v| (v as f64 / 2147483648.0).powi(2)).sum::<f64>() / (data.len() / 2) as f64).sqrt();
        for (codec, quality) in [(Codec::Mp3, 0), (Codec::Mp3, 5), (Codec::Aac, 1)] {
            let s = Settings { codec, quality, ..settings(&dir.join("out")) };
            let (out, notes) = convert(&t, &s, &Default::default(), &AtomicBool::new(false), &|_| {}).unwrap();
            assert_eq!(notes, "");
            let (rate, channels, got) = decoded(&out);
            assert_eq!((rate, channels), (44_100, 2), "{codec:?}");
            // Both kinds of file say where the sound begins and ends.
            assert_eq!(got.len() / 2, frames, "{codec:?}");
            assert!((level(&got) - 0.4 / 2f64.sqrt()).abs() < 0.01, "{codec:?}: level {}", level(&got));
            let read = tags::read(&out.to_string_lossy()).unwrap();
            assert_eq!((read.get("title").map(String::as_str), read.get("artist").map(String::as_str)), (Some("b"), Some("c")), "{codec:?}");
        }
        let streamed = dir.join("s.mp3");
        stream(&t, 0.5, StreamKind::Mp3V4, &mut std::fs::File::create(&streamed).unwrap()).unwrap();
        let (rate, channels, got) = decoded(&streamed);
        assert_eq!((rate, channels), (44_100, 2));
        // No header says where the audio ends: the encoder's delay and padding stay in.
        let extra = got.len() as i64 / 2 - (frames as i64 - 22_050);
        assert!((0..4 * 1152).contains(&extra), "streamed: {extra} frames too many");
        assert!((level(&got) - 0.4 / 2f64.sqrt()).abs() < 0.02, "streamed: level {}", level(&got));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
