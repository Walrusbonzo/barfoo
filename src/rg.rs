//! ReplayGain 2.0 scanning: ITU-R BS.1770 loudness (K-weighting, 400 ms blocks with 75 %
//! overlap, absolute and relative gating) against the -18 LUFS reference, and sample peak.
//! Album gain gates the blocks of all the album's tracks together, not an average.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::decode::Decoder;
use crate::titlefmt::Fields;
use crate::track::Track;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

pub const REFERENCE_LUFS: f64 = -18.0;

/// Loudness measurement of one track.
#[derive(Clone, Debug, Default)]
pub struct Measure {
    /// Channel-weighted mean square of each 400 ms block.
    pub blocks: Vec<f64>,
    /// Highest absolute sample value, 1.0 = full scale.
    pub peak: f64,
}

/// Integrated loudness (LUFS) of a set of blocks; None when everything is gated away.
pub fn loudness(blocks: &[f64]) -> Option<f64> {
    let lufs = |z: f64| -0.691 + 10.0 * z.log10();
    let above: Vec<f64> = blocks.iter().copied().filter(|&z| z > 0.0 && lufs(z) > -70.0).collect();
    if above.is_empty() {
        return None;
    }
    let relative = lufs(above.iter().sum::<f64>() / above.len() as f64) - 10.0;
    let gated: Vec<f64> = above.into_iter().filter(|&z| lufs(z) > relative).collect();
    (!gated.is_empty()).then(|| lufs(gated.iter().sum::<f64>() / gated.len() as f64))
}

pub fn gain(blocks: &[f64]) -> Option<f64> {
    loudness(blocks).map(|l| REFERENCE_LUFS - l)
}

pub fn fmt_gain(g: f64) -> String {
    format!("{g:+.2} dB")
}

pub fn fmt_peak(p: f64) -> String {
    format!("{p:.6}")
}

/// Biquad in direct form I.
#[derive(Clone, Copy, Default)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 3],
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1] - self.a[1] * self.y[0] - self.a[2] * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// The two K-weighting stages for a sample rate (the BS.1770 filters, re-derived for any rate).
fn k_weighting(rate: f64) -> [Biquad; 2] {
    let pi = std::f64::consts::PI;
    let (f0, g, q) = (1681.974450955533, 3.999843853973347, 0.7071752369554196);
    let k = (pi * f0 / rate).tan();
    let vh = 10f64.powf(g / 20.0);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1.0 + k / q + k * k;
    let shelf = Biquad {
        b: [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0],
        a: [1.0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
        ..Default::default()
    };
    let (f0, q) = (38.13547087602444, 0.5003270373238773);
    let k = (pi * f0 / rate).tan();
    let a0 = 1.0 + k / q + k * k;
    let high = Biquad { b: [1.0, -2.0, 1.0], a: [1.0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0], ..Default::default() };
    [shelf, high]
}

/// BS.1770 channel weight for an FFmpeg channel id (LFE is left out).
fn weight(id: i32) -> f64 {
    match id {
        3 => 0.0,
        4 | 5 | 9 | 10 => 1.41,
        _ => 1.0,
    }
}

pub fn measure(t: &Track, cancel: &AtomicBool, progress: &dyn Fn(f64)) -> Result<Measure> {
    let mut dec = Decoder::open(&t.path, t.subtrack)?;
    dec.set_range(t.start, t.end)?;
    let fmt = dec.fmt.clone();
    let ch = fmt.channels as usize;
    let weights: Vec<f64> = (0..ch).map(|i| fmt.chmap.get(i).map(|&id| weight(id)).unwrap_or(1.0)).collect();
    let mut filters: Vec<[Biquad; 2]> = vec![k_weighting(fmt.rate as f64); ch];
    let step = (fmt.rate as usize / 10).max(1); // 100 ms
    let (mut acc, mut in_step) = (0.0f64, 0usize);
    let mut steps: Vec<f64> = Vec::new();
    let mut peak = 0.0f64;
    let duration = if t.end > t.start { t.end - t.start } else { t.duration }.max(0.001);
    let mut done = 0usize;
    while let Some(chunk) = dec.next()? {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("cancelled");
        }
        for frame in chunk.data.chunks_exact(ch) {
            let mut sum = 0.0;
            for (c, &v) in frame.iter().enumerate() {
                let x = v as f64 / 2147483648.0;
                peak = peak.max(x.abs());
                if weights[c] != 0.0 {
                    let s = filters[c][0].run(x);
                    let y = filters[c][1].run(s);
                    sum += weights[c] * y * y;
                }
            }
            acc += sum;
            in_step += 1;
            if in_step == step {
                steps.push(acc);
                acc = 0.0;
                in_step = 0;
            }
        }
        done += chunk.data.len() / ch;
        progress((done as f64 / fmt.rate as f64 / duration).min(1.0));
    }
    // Each 400 ms block is four 100 ms steps: 75 % overlap.
    let blocks = steps.windows(4).map(|w| w.iter().sum::<f64>() / (4 * step) as f64).collect();
    Ok(Measure { blocks, peak })
}

/// How the selection is split into albums.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Tracks,
    SingleAlbum,
    ByTags,
    ByFolders,
}

/// What tracks of one album have in common, by the chosen rule (None: no albums).
pub fn album_key(mode: Mode, t: &Track, f: &Fields) -> Option<String> {
    match mode {
        Mode::Tracks => None,
        Mode::SingleAlbum => Some(String::new()),
        // Each format of an album is an album of its own, as in `sort`: a stereo and a 5.1 mix
        // with the same tags differ in loudness.
        Mode::ByTags => Some(format!(
            "{} | {} {} {} {} {}",
            crate::titlefmt::format("%album artist% | %album%", f),
            t.codec, t.bits, t.rate, t.channels, crate::sort::disc_part(t)
        )),
        Mode::ByFolders => Some(std::path::Path::new(&t.path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()),
    }
}

pub enum Progress {
    At(usize, f64),
    Done(usize, Result<Measure, String>),
    Finished,
}

pub fn spawn(tracks: Vec<Track>, cancel: Arc<AtomicBool>) -> Receiver<Progress> {
    let (tx, rx) = channel();
    let threads = std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(2).clamp(1, 8).min(tracks.len().max(1));
    let tracks = Arc::new(tracks);
    let next = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicUsize::new(threads));
    for _ in 0..threads {
        let (tracks, next, running, tx, cancel) = (tracks.clone(), next.clone(), running.clone(), tx.clone(), cancel.clone());
        std::thread::spawn(move || {
            loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= tracks.len() || cancel.load(Ordering::Relaxed) {
                    break;
                }
                let r = measure(&tracks[i], &cancel, &|f| {
                    let _ = tx.send(Progress::At(i, f));
                });
                let _ = tx.send(Progress::Done(i, r.map_err(|e| format!("{e:#}"))));
            }
            if running.fetch_sub(1, Ordering::SeqCst) == 1 {
                let _ = tx.send(Progress::Finished);
            }
        });
    }
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_tone() {
        // BS.1770: a 997 Hz sine at -3.01 dBFS (amplitude 0.7071) in one front channel reads
        // -3.01 LKFS... within the K-filter's gain at 997 Hz, i.e. about -3.0 LUFS.
        let rate = 48000.0;
        let mut f = k_weighting(rate);
        let step = 4800;
        let mut steps = vec![];
        let (mut acc, mut n) = (0.0, 0);
        for i in 0..(rate as usize * 5) {
            let x = 0.5 * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / rate).sin();
            let s = f[0].run(x);
            let y = f[1].run(s);
            acc += y * y;
            n += 1;
            if n == step {
                steps.push(acc);
                acc = 0.0;
                n = 0;
            }
        }
        let blocks: Vec<f64> = steps.windows(4).map(|w| w.iter().sum::<f64>() / (4 * step) as f64).collect();
        let l = loudness(&blocks).unwrap();
        // 0.5 amplitude = -6.02 dBFS peak, -9.03 dB mean square; K-weighting adds ~+0.69 at 1 kHz.
        assert!((l - (-9.03 - 0.691 + 0.691)).abs() < 0.1, "{l}");
    }

    #[test]
    fn albums_by_tags_split_by_format() {
        let f = Fields::from([("album".to_string(), "X".to_string()), ("artist".to_string(), "A".to_string())]);
        let t = |path: &str, subtrack, bits, channels| Track { path: path.into(), subtrack, codec: "flac".into(), bits, rate: 96000, channels, ..Default::default() };
        let key = |t: Track| album_key(Mode::ByTags, &t, &f);
        let stereo = key(t("/a/1.flac", 0, 24, 2));
        assert_eq!(stereo, key(t("/b/2.flac", 0, 24, 2)));
        assert_ne!(stereo, key(t("/a/1.flac", 0, 24, 6)));
        assert_ne!(stereo, key(t("/a/1.flac", 0, 16, 2)));
        // Two parts of a disc image, alike in format.
        assert_eq!(key(t("/d.iso", 101, 24, 2)), key(t("/d.iso", 102, 24, 2)));
        assert_ne!(key(t("/d.iso", 101, 24, 2)), key(t("/d.iso", 201, 24, 2)));
    }
}
