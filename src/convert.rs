//! The converter uses native FLAC and WavPack encoders and FFmpeg for MP3 and AAC.
//!
//! Untouched audio stays bit-exact: when no remix, resample or bit-depth reduction is
//! asked for, samples go to the encoder as decoded. Otherwise the work is done in 64-bit
//! float and quantised once at the end, with TPDF dither below 32 bits.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::decode::{Decoder, PcmFormat};
use crate::flac::encoder::{Config as FlacConfig, Encoder as FlacEncoder};
use crate::lossy;
use ffmpeg_next as ff;
use crate::tags;
use crate::titlefmt::{self, Fields};
use crate::track::Track;
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Codec {
    Flac,
    WavPack,
    Mp3,
    Aac,
}

pub const CODECS: [(Codec, &str); 4] =
    [(Codec::Flac, "FLAC"), (Codec::WavPack, "WavPack"), (Codec::Mp3, "MP3 (LAME)"), (Codec::Aac, "AAC (FFmpeg)")];

impl Codec {
    pub fn ext(self) -> &'static str {
        match self {
            Codec::Flac => "flac",
            Codec::WavPack => "wv",
            Codec::Mp3 => "mp3",
            Codec::Aac => "m4a",
        }
    }

    /// Quality settings offered, and the default among them.
    pub fn qualities(self) -> (&'static [&'static str], usize) {
        match self {
            Codec::Flac => (
                &["Level 0 (fastest)", "Level 1", "Level 2", "Level 3", "Level 4", "Level 5", "Level 6", "Level 7", "Level 8 (smallest)"],
                5,
            ),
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
}

pub const DEFAULT_PATTERN: &str = "%album artist%/[%date% - ]%album%/[%discnumber%.]%tracknumber%. %title%";

pub enum Progress {
    /// Job index, how far through it (0 to 1).
    At(usize, f64),
    /// Job index and the output file, or why it failed. `Ok` may carry a note.
    Done(usize, Result<(PathBuf, String), String>),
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
    let threads = std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(2).clamp(1, 8).min(tracks.len().max(1));
    let tracks = Arc::new(tracks);
    let next = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicUsize::new(threads));
    // The converted files, for the scan after the last one.
    let outputs: Arc<std::sync::Mutex<Vec<Option<PathBuf>>>> = Arc::new(std::sync::Mutex::new(vec![None; tracks.len()]));
    // The output files taken by this conversion's tracks so far: two tracks whose names come
    // out the same must not write one file.
    let taken: Arc<std::sync::Mutex<HashSet<PathBuf>>> = Arc::default();
    for _ in 0..threads {
        let (tracks, next, running, tx, cancel, s, outputs, taken) =
            (tracks.clone(), next.clone(), running.clone(), tx.clone(), cancel.clone(), settings.clone(), outputs.clone(), taken.clone());
        std::thread::spawn(move || {
            loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= tracks.len() || cancel.load(Ordering::Relaxed) {
                    break;
                }
                let r = convert(&tracks[i], &s, &taken, &cancel, &|f| {
                    let _ = tx.send(Progress::At(i, f));
                });
                if let Ok((path, _)) = &r {
                    outputs.lock().unwrap()[i] = Some(path.clone());
                }
                let _ = tx.send(Progress::Done(i, r.map_err(|e| format!("{e:#}"))));
            }
            if running.fetch_sub(1, Ordering::SeqCst) == 1 {
                if s.scan_output != OutputScan::Off && !cancel.load(Ordering::Relaxed) {
                    let outputs = std::mem::take(&mut *outputs.lock().unwrap());
                    scan_outputs(&outputs, s.scan_output, &cancel, &tx);
                }
                let _ = tx.send(Progress::Finished);
            }
        });
    }
    rx
}

/// Measure the converted files' loudness and write ReplayGain tags into them: track gain, and
/// with `Albums` album gain for the files of each album (by tags). `outputs` is by job.
fn scan_outputs(outputs: &[Option<PathBuf>], mode: OutputScan, cancel: &Arc<AtomicBool>, tx: &std::sync::mpsc::Sender<Progress>) {
    // The converted files as tracks, and which job each is.
    let mut jobs = Vec::new();
    let mut tracks = Vec::new();
    for (i, p) in outputs.iter().enumerate() {
        let Some(p) = p else { continue };
        let path = p.to_string_lossy();
        match crate::decode::probe_file(&path).map(|t| t.into_iter().next()) {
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
    let rx = crate::rg::spawn(tracks.clone(), cancel.clone());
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
    let keys: Vec<Option<String>> = tracks
        .iter()
        .map(|t| (mode == OutputScan::Albums).then(|| crate::rg::album_key(crate::rg::Mode::ByTags, t, &tags::fields(t))).flatten())
        .collect();
    let albums = crate::rg::albums(&keys, &measures);
    for (k, t) in tracks.iter().enumerate() {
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
                    tags::read(&t.path)
                        .and_then(|cur| tags::write(&t.path, &cur, &f))
                        .map(|_| format!("ReplayGain {}", said.join(", ")))
                        .map_err(|e| format!("ReplayGain tags not written: {e:#}"))
                }
            }
            Some(Err(e)) => Err(format!("ReplayGain scan failed: {e}")),
            None => Err("ReplayGain scan didn't finish".into()),
        };
        let _ = tx.send(Progress::Scanned(jobs[k], r));
    }
}

/// What the encoder can take, adjusted from what was asked.
struct Plan {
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
    if matches!(s.codec, Codec::Flac | Codec::Aac) && (layout.len() > 8 || s.codec == Codec::Aac && layout.contains(&12)) {
        layout = LAYOUTS[4].1.to_vec();
        let what = if s.codec == Codec::Flac { "FLAC can't hold more than 8 channels" } else { "AAC can't hold these channels" };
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
        Codec::Flac | Codec::WavPack => {}
    }
    // A rate the format hasn't got becomes the next one up that it has.
    if let Some(spec) = lossy_spec(s.codec, s.quality, layout.len()) {
        if let Some(&r) = spec.rates().iter().find(|&&r| r >= rate).filter(|&&r| r != rate) {
            notes.push(format!("{} has no {} Hz: resampled to {} kHz", if s.codec == Codec::Mp3 { "MP3" } else { "AAC" }, rate, r as f64 / 1000.0));
            rate = r;
        }
    }
    Plan { layout, rate, bits, notes }
}

/// The source's channels in WAV order, as far as WAV can describe them.
fn source_layout(chmap: &[i32]) -> Vec<i32> {
    let mut ids = chmap.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() == chmap.len() && ids.iter().all(|&i| (0..18).contains(&i)) { ids } else { chmap.to_vec() }
}

/// Mix weights, `[output][input]`. Missing channels fold into their neighbours with the usual
/// ITU-R BS.775 coefficients (centre and surrounds at -3 dB, LFE dropped); front outputs
/// that receive several channels are scaled so they cannot clip, and surround outputs that
/// merge side and back channels (7.1 to 5.1) add them at -3 dB each.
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
                    put(&mut m, 2, i, 1.0);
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
    if layout.windows(2).all(|w| w[0] < w[1]) && layout.iter().all(|&i| (0..18).contains(&i)) {
        layout.iter().fold(0, |m, &i| m | 1 << i)
    } else {
        0
    }
}

/// Sample-rate conversion of interleaved f64 with the SoX engine at full precision.
struct Swr {
    ctx: *mut ff::ffi::SwrContext,
    ch: usize,
}

impl Swr {
    fn new(ch: usize, from: u32, to: u32) -> Result<Self> {
        unsafe {
            let mut layout: ff::ffi::AVChannelLayout = std::mem::zeroed();
            ff::ffi::av_channel_layout_default(&mut layout, ch as i32);
            let mut ctx = std::ptr::null_mut();
            let fmt = ff::ffi::AVSampleFormat::AV_SAMPLE_FMT_DBL;
            let r = ff::ffi::swr_alloc_set_opts2(&mut ctx, &layout, fmt, to as i32, &layout, fmt, from as i32, 0, std::ptr::null_mut());
            ff::ffi::av_channel_layout_uninit(&mut layout);
            if r < 0 {
                bail!("cannot set up sample rate conversion");
            }
            let (engine, precision) = (c"resampler", c"precision");
            ff::ffi::av_opt_set_int(ctx as *mut _, engine.as_ptr(), 1, 0);
            ff::ffi::av_opt_set_double(ctx as *mut _, precision.as_ptr(), 28.0, 0);
            // FFmpeg's own resampler only if this build lacks SoX's, as for playback.
            let mut ok = ff::ffi::swr_init(ctx) >= 0;
            if !ok {
                ff::ffi::av_opt_set_int(ctx as *mut _, engine.as_ptr(), 0, 0);
                ok = ff::ffi::swr_init(ctx) >= 0;
            }
            if !ok {
                ff::ffi::swr_free(&mut ctx);
                bail!("cannot set up sample rate conversion");
            }
            Ok(Swr { ctx, ch })
        }
    }

    /// Convert some input; empty input drains the filter.
    fn run(&mut self, input: &[f64]) -> Vec<f64> {
        unsafe {
            let n = (input.len() / self.ch) as i32;
            let cap = ff::ffi::swr_get_out_samples(self.ctx, n).max(0) as usize;
            let mut out = vec![0.0f64; cap * self.ch];
            let mut op = out.as_mut_ptr() as *mut u8;
            let ip = input.as_ptr() as *const u8;
            let inp: *const *const u8 = if n == 0 { std::ptr::null() } else { &ip };
            let got = ff::ffi::swr_convert(self.ctx, &mut op as *mut *mut u8 as _, cap as i32, inp as _, n).max(0);
            out.truncate(got as usize * self.ch);
            out
        }
    }
}

impl Drop for Swr {
    fn drop(&mut self) {
        unsafe { ff::ffi::swr_free(&mut self.ctx) }
    }
}

/// Quantise to `bits` with TPDF dither (none at 32 bits), counting clipped samples.
struct Quantiser {
    bits: u8,
    state: u64,
    clipped: u64,
}

impl Quantiser {
    fn uniform(&mut self) -> f64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        (self.state >> 11) as f64 / (1u64 << 53) as f64
    }

    fn run(&mut self, x: f64) -> i32 {
        let scale = (1u64 << (self.bits - 1)) as f64;
        let mut v = x * scale;
        if self.bits < 32 {
            v += self.uniform() - self.uniform();
        }
        let v = v.round();
        let (lo, hi) = (-scale, scale - 1.0);
        if v < lo || v > hi {
            self.clipped += 1;
        }
        v.clamp(lo, hi) as i64 as i32
    }
}

/// What barfoo's FLAC encoder is to make of a pump's audio: compression level `quality`, the
/// tags, and the channel mask as the `flac` program stores it.
fn flac_config(pump: &Pump, quality: usize, fields: &Fields) -> FlacConfig {
    let mut c = FlacConfig::new(pump.rate, pump.out_ch as u32, pump.bits as u32);
    c.level = quality as u32;
    c.tags = tags::writable_fields(fields).map(|(k, v)| format!("{}={v}", tags::vorbis_key(k))).collect();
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
        Codec::Flac | Codec::WavPack => None,
    }
}

/// Decoded audio on its way to an encoder: remixed, resampled and quantised as planned.
struct Pump {
    mix: Vec<Vec<f64>>,
    /// The mix when it only moves channels: then samples go through untouched.
    perm: Option<Vec<Option<usize>>>,
    swr: Option<Swr>,
    q: Quantiser,
    /// Work in float (remix, resample or fewer bits); otherwise copy samples bit-exact.
    float: bool,
    in_ch: usize,
    out_ch: usize,
    bits: u8,
    rate: u32,
    layout: Vec<i32>,
}

impl Pump {
    fn new(fmt: &PcmFormat, p: &Plan, mix: Vec<Vec<f64>>) -> Result<Self> {
        let perm = as_permutation(&mix);
        let swr = if p.rate != fmt.rate { Some(Swr::new(p.layout.len(), fmt.rate, p.rate)?) } else { None };
        let float = perm.is_none() || swr.is_some() || p.bits < fmt.bits;
        let q = Quantiser { bits: p.bits, state: 0x2545_f491_4f6c_dd1d, clipped: 0 };
        Ok(Pump { mix, perm, swr, q, float, in_ch: fmt.channels as usize, out_ch: p.layout.len(), bits: p.bits, rate: p.rate, layout: p.layout.clone() })
    }

    /// Give all of `dec` to `put`, as interleaved samples left-justified in i32. `progress` gets
    /// the source frames done so far.
    fn run(&mut self, dec: &mut Decoder, put: &mut dyn FnMut(&[i32]) -> Result<()>, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
        let (in_ch, out_ch) = (self.in_ch, self.out_ch);
        // The encoder can borrow the decoded chunk when no samples move.
        let direct = !self.float && in_ch == out_ch
            && self.perm.as_ref().is_some_and(|p| p.iter().copied().eq((0..in_ch).map(Some)));
        let shift = 32 - self.bits as u32;
        let mut buf: Vec<i32> = Vec::new();
        let quantise = |buf: &mut Vec<i32>, q: &mut Quantiser, data: &[f64]| buf.extend(data.iter().map(|&x| q.run(x) << shift));
        let mut done = 0u64;
        while let Some(chunk) = dec.next()? {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            buf.clear();
            let frames = chunk.data.len() / in_ch;
            if self.float {
                let mut mixed = vec![0.0f64; frames * out_ch];
                for f in 0..frames {
                    let src = &chunk.data[f * in_ch..f * in_ch + in_ch];
                    for (o, row) in self.mix.iter().enumerate() {
                        mixed[f * out_ch + o] = row.iter().zip(src).map(|(w, v)| w * *v as f64).sum::<f64>() / 2147483648.0;
                    }
                }
                let data = match self.swr.as_mut() {
                    Some(r) => r.run(&mixed),
                    None => mixed,
                };
                quantise(&mut buf, &mut self.q, &data);
            } else if !direct {
                let perm = self.perm.as_ref().unwrap();
                for src in chunk.data.chunks_exact(in_ch) {
                    buf.extend(perm.iter().map(|p| p.map_or(0, |i| src[i])));
                }
            }
            put(if direct { &chunk.data } else { &buf })?;
            done += frames as u64;
            progress(done);
        }
        if let Some(r) = self.swr.as_mut() {
            buf.clear();
            let tail = r.run(&[]);
            quantise(&mut buf, &mut self.q, &tail);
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
            codec, quality, hybrid: None, bits: Some(16), rate, layout: Some(1), foobar_downmix: false, folder: None,
            pattern: String::new(), overwrite: false, input_gain: InputGain::Off, prevent_clipping: true,
            scan_output: OutputScan::Off,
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
    if start > 0.0 {
        dec.seek(start)?;
    }
    let fmt = dec.fmt.clone();
    let p = plan(&fmt, &kind.settings(&fmt));
    let pump = Pump::new(&fmt, &p, matrix(&fmt.chmap, &p.layout))?;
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
fn encode_flac(dec: &mut Decoder, pump: &mut Pump, quality: usize, fields: &Fields, tmp: &Path, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
    let file = std::fs::File::create(tmp).with_context(|| format!("create {}", tmp.display()))?;
    let mut config = flac_config(pump, quality, fields);
    // Room to edit tags in place, as much as the `flac` program leaves.
    config.padding = Some(8192);
    let enc = FlacEncoder::new_seekable(std::io::BufWriter::with_capacity(1 << 20, file), config)?;
    pump.run_flac(dec, enc, cancel, progress)
}

/// Write the pump's audio to the file `tmp` as MP3 or AAC, with the tags.
fn encode_lossy(dec: &mut Decoder, pump: &mut Pump, spec: lossy::Spec, fields: &Fields, tmp: &Path, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
    let enc = lossy::Encoder::to_file(spec, pump.out_ch, channel_mask(&pump.layout), pump.rate, &tags::ffmpeg_pairs(fields), tmp)?;
    pump.run_lossy(dec, enc, cancel, progress)
}

fn encode_wavpack(dec: &mut Decoder, pump: &mut Pump, s: &Settings, fields: &Fields, tmp: &Path, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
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
    tag_wavpack(fields, tmp)
}

/// The correction file that goes with a .wv file.
fn correction(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("c");
    name.into()
}

fn tag_wavpack(fields: &Fields, tmp: &Path) -> Result<()> {
    let tags: Fields = tags::writable_fields(fields).map(|(k, v)| (k.clone(), v.clone())).collect();
    if !tags.is_empty() {
        tags::write_wavpack(tmp.to_str().context("invalid output path")?, &Fields::new(), &tags)?;
    }
    Ok(())
}

/// Whether the settings leave the audio as it is.
fn unchanged(s: &Settings) -> bool {
    s.hybrid.is_none() && s.bits.is_none() && s.rate.is_none() && s.layout.is_none() && s.input_gain == InputGain::Off
}

/// Write a track's DSD to the file `tmp` as DSD in WavPack. `progress` gets the seconds done.
fn encode_dsd(dsd: &mut crate::dsdsrc::Dsd, s: &Settings, fields: &Fields, tmp: &Path, cancel: &AtomicBool, progress: &dyn Fn(f64)) -> Result<()> {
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
    tag_wavpack(fields, tmp)
}

/// Convert one track. Returns the output file and any notes. `taken` holds the output files
/// of the conversion's other tracks: one already there is not written again.
fn convert(t: &Track, s: &Settings, taken: &std::sync::Mutex<HashSet<PathBuf>>, cancel: &AtomicBool, progress: &dyn Fn(f64)) -> Result<(PathBuf, String)> {
    let fields = tags::fields(t);
    let out = output_path(t, &fields, s);
    // A file on a share has no such path, nor has an output that isn't there yet.
    if out.canonicalize().is_ok_and(|o| Path::new(&t.path).canonicalize().is_ok_and(|s| s == o)) {
        bail!("the output would replace the source file");
    }
    if !taken.lock().unwrap().insert(out.clone()) {
        bail!("{} is another track's output in this conversion too (skipped)", out.display());
    }
    if out.exists() && !s.overwrite {
        bail!("{} already exists (skipped)", out.display());
    }
    let wavpack = s.codec == Codec::WavPack;
    let exact = wavpack && s.hybrid.is_some_and(|h| h.correction);
    if exact && correction(&out).exists() && !s.overwrite {
        bail!("{} already exists (skipped)", correction(&out).display());
    }
    let dir = out.parent().context("no output folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    // Numbered, so that no two conversions running at once ever write the same one.
    static PART: AtomicUsize = AtomicUsize::new(0);
    let part = PART.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.barfoo-part{part}.{}", out.file_stem().unwrap_or_default().to_string_lossy(), s.codec.ext()));

    let duration = if t.end > t.start { t.end - t.start } else { t.duration }.max(0.001);
    let last = std::cell::Cell::new(0.0);
    let report = |seconds: f64| {
        let at = (seconds / duration).min(1.0);
        if at - last.get() >= 0.01 {
            progress(at);
            last.set(at);
        }
    };
    let place = |made: Result<()>| -> Result<()> {
        // The correction file first: the other one is good without it, but not the other way round.
        let made = made.and_then(|()| {
            if exact {
                let to = correction(&out);
                std::fs::rename(correction(&tmp), &to).with_context(|| format!("move into place: {}", to.display()))?;
            } else if wavpack && out.exists() {
                // Of the file that is replaced.
                let _ = std::fs::remove_file(correction(&out));
            }
            Ok(())
        });
        if let Err(e) = made {
            let _ = std::fs::remove_file(&tmp);
            if exact {
                let _ = std::fs::remove_file(correction(&tmp));
            }
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, &out) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("move into place: {}", out.display()));
        }
        progress(1.0);
        Ok(())
    };
    if wavpack && unchanged(s) {
        if let Some(mut dsd) = crate::dsdsrc::Dsd::open(t)? {
            place(encode_dsd(&mut dsd, s, &fields, &tmp, cancel, &report))?;
            return Ok((out, "kept as DSD".into()));
        }
    }

    let mut dec = Decoder::open(&t.path, t.subtrack)?;
    dec.set_range(t.start, t.end)?;
    let fmt = dec.fmt.clone();
    let p = plan(&fmt, s);
    let mut mix = match s.foobar_downmix {
        // foobar2000's own table where it has one (stereo, mono), its manner elsewhere.
        true => foobar_matrix(&fmt.chmap, &p.layout).unwrap_or_else(|| fold(&fmt.chmap, &p.layout, true)),
        false => matrix(&fmt.chmap, &p.layout),
    };
    // ReplayGain from the source's tags, folded into the mix: any gain sends the audio through
    // the float path (dithered, clipping counted), and drops the source's ReplayGain tags below,
    // which no longer describe it.
    let gain_note = match s.input_gain {
        InputGain::Off => None,
        g => Some(match crate::rg::factor(&fields, g == InputGain::Album, s.prevent_clipping) {
            Some((factor, note)) => {
                if factor != 1.0 {
                    mix.iter_mut().flatten().for_each(|w| *w *= factor);
                }
                format!("applied {note}")
            }
            None => "no ReplayGain tags: level left as it is".to_string(),
        }),
    };
    let mut pump = Pump::new(&fmt, &p, mix)?;
    // Loudness measured on the original no longer applies once the audio is changed.
    let mut fields = fields;
    if pump.float {
        fields.retain(|k, _| !k.starts_with("replaygain_"));
    }
    let report = |done: u64| report(done as f64 / fmt.rate as f64);
    let made = match (s.codec, lossy_spec(s.codec, s.quality, pump.out_ch)) {
        (Codec::Flac, _) => encode_flac(&mut dec, &mut pump, s.quality, &fields, &tmp, cancel, &report),
        (_, Some(spec)) => encode_lossy(&mut dec, &mut pump, spec, &fields, &tmp, cancel, &report),
        _ => encode_wavpack(&mut dec, &mut pump, s, &fields, &tmp, cancel, &report),
    };
    place(made)?;
    let mut notes = p.notes;
    notes.extend(gain_note);
    if pump.q.clipped > 0 {
        notes.push(format!("{} samples clipped", pump.q.clipped));
    }
    Ok((out, notes.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // Mono feeds both fronts at full level.
        assert_eq!(matrix(&[2], LAYOUTS[1].1), vec![vec![1.0], vec![1.0]]);
    }

    /// FLAC to FLAC with nothing changed: the copy decodes to the same samples, and carries the
    /// same MD5. A stream from part way through has the rest of them.
    #[test]
    fn flac_to_flac_is_bit_perfect() {
        crate::decode::init();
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
            let mut e = FlacEncoder::new_seekable(std::fs::File::create(&source).unwrap(), FlacConfig::new(44_100, channels as u32, bits as u32)).unwrap();
            e.write_interleaved_left_justified(&samples).unwrap();
            e.finish().unwrap();
            let t = Track { path: source.to_string_lossy().into_owned(), title: "b".into(), duration: 1.13, ..Default::default() };
            let s = Settings {
                codec: Codec::Flac, quality: 8, hybrid: None, bits: None, rate: None, layout: None, foobar_downmix: false, folder: Some(dir.join("out")),
                pattern: "%title%".into(), overwrite: true, input_gain: InputGain::Off, prevent_clipping: true, scan_output: OutputScan::Off,
            };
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

    /// MP3 (LAME) and AAC through the FFmpeg libraries: files that hold the tags and the
    /// source's length, and the phone's MP3 stream from a position.
    #[test]
    fn mp3_and_aac_through_ffmpeg() {
        crate::decode::init();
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
        let mut e = FlacEncoder::new_seekable(std::fs::File::create(&source).unwrap(), FlacConfig::new(44_100, 2, 16)).unwrap();
        e.write_interleaved_left_justified(&samples).unwrap();
        e.finish().unwrap();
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
            let s = Settings {
                codec, quality, hybrid: None, bits: None, rate: None, layout: None, foobar_downmix: false, folder: Some(dir.join("out")),
                pattern: "%title%".into(), overwrite: true, input_gain: InputGain::Off, prevent_clipping: true, scan_output: OutputScan::Off,
            };
            let (out, notes) = convert(&t, &s, &Default::default(), &AtomicBool::new(false), &|_| {}).unwrap();
            assert_eq!(notes, "");
            let (rate, channels, got) = decoded(&out);
            assert_eq!((rate, channels), (44_100, 2), "{codec:?}");
            // MP3 records its padding, so the length is exact; AAC's last frame may show.
            let extra = got.len() / 2 - frames;
            assert!(if codec == Codec::Mp3 { extra == 0 } else { extra < 2048 }, "{codec:?}: {extra} frames too many");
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
