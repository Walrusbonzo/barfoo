//! ISO Track Loading: which versions of a disc's music are listed as tracks. A disc offers
//! one or more versions of each programme (an SACD's stereo and multichannel areas, a
//! DVD-Audio disc's alternate mixes, a Blu-ray playlist's audio streams), each in a format
//! such as "MLP / 24bit / 96kHz / 5.1". The user ranks the formats in two lists, multichannel
//! and stereo; barfoo lists the best-ranked multichannel version, and the best-ranked stereo
//! one too when asked (or when there is no multichannel version).

#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, RwLock};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Format {
    /// "DSD", "DST", "MLP", "PCM", "TrueHD", "DTS-HD MA", "DTS-HD HRA", "AC-3"...
    pub codec: String,
    /// Bits per sample (1 for DSD; 0 for lossy streams, which have none).
    pub bits: u8,
    pub rate: u32,
    /// Full-range channels and LFE channels: 5.1 is (5, 1).
    pub main: u8,
    pub lfe: u8,
}

/// Codecs barfoo prefers when nothing is ranked yet, best first.
const CODEC_ORDER: &[&str] = &["TrueHD", "DTS-HD MA", "MLP", "PCM", "DST", "DSD", "DTS-HD HRA", "E-AC-3", "DTS", "AC-3"];

pub fn rate_text(rate: u32) -> String {
    if rate >= 1_000_000 {
        format!("{:.2}MHz", rate as f64 / 1e6)
    } else if rate % 1000 == 0 {
        format!("{}kHz", rate / 1000)
    } else {
        format!("{:.1}kHz", rate as f64 / 1000.0)
    }
}

fn parse_rate(t: &str) -> Option<u32> {
    if let Some(m) = t.strip_suffix("MHz") {
        // 2.82MHz stands for 2822400 Hz (64 times 44.1 kHz).
        let mhz: f64 = m.parse().ok()?;
        let multiple = (mhz * 1e6 / 44100.0).round() as u32;
        Some(multiple * 44100)
    } else {
        Some((t.strip_suffix("kHz")?.parse::<f64>().ok()? * 1000.0).round() as u32)
    }
}

impl Format {
    /// Layout from a channel count: 6 is 5.1 and 8 is 7.1 (SACD and the usual surround
    /// layouts), anything else has no LFE.
    pub fn layout_of(channels: u16) -> (u8, u8) {
        match channels {
            6 => (5, 1),
            8 => (7, 1),
            n => (n.min(255) as u8, 0),
        }
    }

    /// FFmpeg could tell nothing about the stream (no rate): not offered in the lists, and
    /// ranked below every stream it could describe.
    pub fn unknown(&self) -> bool {
        self.rate == 0
    }

    /// "MLP / 24bit / 96kHz / 5.1".
    pub fn label(&self) -> String {
        if self.unknown() {
            return format!("{} / details unknown", self.codec);
        }
        let bits = if self.bits > 0 { format!("{}bit", self.bits) } else { "lossy".to_string() };
        format!("{} / {bits} / {} / {}.{}", self.codec, rate_text(self.rate), self.main, self.lfe)
    }

    pub fn parse(label: &str) -> Option<Format> {
        let parts: Vec<&str> = label.split(" / ").collect();
        let [codec, bits, rate, layout] = parts[..] else { return None };
        let bits = if bits == "lossy" { 0 } else { bits.strip_suffix("bit")?.parse().ok()? };
        let (main, lfe) = layout.split_once('.')?;
        Some(Format { codec: codec.to_string(), bits, rate: parse_rate(rate)?, main: main.parse().ok()?, lfe: lfe.parse().ok()? })
    }

    pub fn multichannel(&self) -> bool {
        self.main + self.lfe > 2
    }

    fn lossless(&self) -> bool {
        matches!(self.codec.as_str(), "DSD" | "DST" | "MLP" | "PCM" | "TrueHD" | "DTS-HD MA")
    }

    /// Where barfoo puts a format nobody has ranked: lossless first, then more channels,
    /// higher rate and depth, then by codec.
    fn default_key(&self) -> (bool, bool, std::cmp::Reverse<u8>, std::cmp::Reverse<u8>, std::cmp::Reverse<u32>, std::cmp::Reverse<u8>, usize) {
        use std::cmp::Reverse;
        let codec = CODEC_ORDER.iter().position(|c| *c == self.codec).unwrap_or(CODEC_ORDER.len());
        (self.unknown(), !self.lossless(), Reverse(self.main + self.lfe), Reverse(self.main), Reverse(self.rate), Reverse(self.bits), codec)
    }
}

/// The user's choices, as the ISO Track Loading window keeps them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prefs {
    /// List every version of each disc, ignoring the lists.
    pub all: bool,
    /// List the best stereo version as well as the best multichannel one.
    pub both: bool,
    /// Format labels, best first.
    pub multi: Vec<String>,
    pub stereo: Vec<String>,
}

pub const KEY_ALL: &str = "iso.all";
pub const KEY_BOTH: &str = "iso.both";
pub const KEY_MULTI: &str = "iso.multi";
pub const KEY_STEREO: &str = "iso.stereo";
/// The Android app's single list (multi-channel and stereo together): where each kind sits.
pub const KEY_ORDER: &str = "iso.order";
/// Every format seen on a disc so far, so the lists can offer them.
pub const KEY_KNOWN: &str = "iso.known";

static PREFS: RwLock<Option<Prefs>> = RwLock::new(None);
/// Formats seen (labels), and how many disc versions in each, since barfoo started.
static KNOWN: Mutex<Option<BTreeSet<String>>> = Mutex::new(None);
static COUNTS: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

fn db() -> Option<rusqlite::Connection> {
    let c = rusqlite::Connection::open(crate::config::data_dir().join("barfoo.db")).ok()?;
    let _ = c.execute_batch("PRAGMA busy_timeout=3000;");
    Some(c)
}

fn setting(c: &rusqlite::Connection, key: &str) -> Option<String> {
    c.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0)).ok()
}

fn lines(v: Option<String>) -> Vec<String> {
    v.unwrap_or_default().lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// Read the choices from the database (at start; the window sets them with `set_prefs`).
pub fn load() {
    let Some(c) = db() else { return };
    let p = Prefs {
        all: setting(&c, KEY_ALL).as_deref() == Some("1"),
        both: setting(&c, KEY_BOTH).as_deref() == Some("1"),
        multi: lines(setting(&c, KEY_MULTI)),
        stereo: lines(setting(&c, KEY_STEREO)),
    };
    *PREFS.write().unwrap() = Some(p);
    *KNOWN.lock().unwrap() = Some(lines(setting(&c, KEY_KNOWN)).into_iter().collect());
}

pub fn prefs() -> Prefs {
    PREFS.read().unwrap().clone().unwrap_or_default()
}

pub fn set_prefs(p: Prefs) {
    *PREFS.write().unwrap() = Some(p);
}

/// Both lists as one, for the Android app: the saved arrangement of multi-channel and stereo
/// places (the app's), filled from the two lists in their own order (which the Linux window may
/// have changed since). Without one, every stereo format comes after the multi-channel ones.
pub fn combined(p: &Prefs) -> Vec<String> {
    let known = known();
    let mut multi = ordered(&p.multi, &known, true).into_iter();
    let mut stereo = ordered(&p.stereo, &known, false).into_iter();
    let order = db().map(|c| lines(setting(&c, KEY_ORDER))).unwrap_or_default();
    let mut out = Vec::new();
    for kind in order.iter().filter_map(|l| Format::parse(l)).map(|f| f.multichannel()) {
        if let Some(l) = if kind { multi.next() } else { stereo.next() } {
            out.push(l);
        }
    }
    out.extend(multi);
    out.extend(stereo);
    out
}

/// Save the app's single list: its arrangement, and the two lists it holds.
pub fn save_combined(all: bool, both: bool, order: Vec<String>) {
    let kind = |l: &String, multi: bool| Format::parse(l).is_some_and(|f| f.multichannel() == multi);
    let p = Prefs {
        all,
        both,
        multi: order.iter().filter(|l| kind(l, true)).cloned().collect(),
        stereo: order.iter().filter(|l| kind(l, false)).cloned().collect(),
    };
    if let Some(c) = db() {
        let _ = c.execute("INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)", rusqlite::params![KEY_ORDER, order.join("\n")]);
    }
    save(p);
}

/// Keep the choices in the database and use them for discs added from now on.
pub fn save(p: Prefs) {
    if let Some(c) = db() {
        let set = |k: &str, v: &str| {
            let _ = c.execute("INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)", rusqlite::params![k, v]);
        };
        set(KEY_ALL, if p.all { "1" } else { "0" });
        set(KEY_BOTH, if p.both { "1" } else { "0" });
        set(KEY_MULTI, &p.multi.join("\n"));
        set(KEY_STEREO, &p.stereo.join("\n"));
    }
    set_prefs(p);
}

/// Every format seen on a disc (in the database and since barfoo started).
pub fn known() -> Vec<Format> {
    let mut k = KNOWN.lock().unwrap();
    k.get_or_insert_with(|| db().map(|c| lines(setting(&c, KEY_KNOWN)).into_iter().collect()).unwrap_or_default())
        .iter()
        .filter_map(|l| Format::parse(l))
        .filter(|f| !f.unknown())
        .collect()
}

/// How many disc versions of each format were seen since barfoo started.
pub fn counts() -> BTreeMap<String, usize> {
    COUNTS.lock().unwrap().clone()
}

/// Formats a disc offers: remembered (and saved, when new) so the lists can show them.
pub fn note(formats: &[Format]) {
    let mut counts = COUNTS.lock().unwrap();
    for f in formats {
        *counts.entry(f.label()).or_default() += 1;
    }
    drop(counts);
    let mut k = KNOWN.lock().unwrap();
    let set = k.get_or_insert_with(|| db().map(|c| lines(setting(&c, KEY_KNOWN)).into_iter().collect()).unwrap_or_default());
    let before = set.len();
    set.extend(formats.iter().filter(|f| !f.unknown()).map(Format::label));
    if set.len() != before {
        let all = set.iter().cloned().collect::<Vec<_>>().join("\n");
        if let Some(c) = db() {
            let _ = c.execute("INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)", rusqlite::params![KEY_KNOWN, all]);
        }
    }
}

/// A list in the order the window shows it: the user's order, then any other format of the
/// kind (multichannel or stereo) in barfoo's own order.
pub fn ordered(ranked: &[String], others: &[Format], multichannel: bool) -> Vec<String> {
    let mut out: Vec<String> = ranked.iter().filter(|l| Format::parse(l).is_some_and(|f| f.multichannel() == multichannel)).cloned().collect();
    let mut rest: Vec<&Format> = others.iter().filter(|f| f.multichannel() == multichannel && !out.contains(&f.label())).collect();
    rest.sort_by_key(|f| f.default_key());
    rest.dedup();
    out.extend(rest.into_iter().map(Format::label));
    out
}

fn rank(f: &Format, list: &[String]) -> (bool, usize, impl Ord) {
    (f.unknown(), list.iter().position(|l| *l == f.label()).unwrap_or(list.len()), f.default_key())
}

/// Which of a programme's versions to list (indexes into `versions`): the best-ranked
/// multichannel one, then the best-ranked stereo one when the choices ask for both or the
/// programme has no multichannel version.
pub fn choose(versions: &[Format]) -> Vec<usize> {
    if listing_every() {
        return (0..versions.len()).collect();
    }
    choose_with(&prefs(), versions)
}

/// The best-ranked version of one kind (multichannel or stereo) among `versions`, by the
/// saved choices; on a tie (the same format more than once) the first.
pub fn best(versions: &[Format], multichannel: bool) -> Option<usize> {
    let p = prefs();
    let list = if multichannel { &p.multi } else { &p.stereo };
    versions.iter().enumerate().filter(|(_, f)| f.multichannel() == multichannel).min_by_key(|(i, f)| (rank(f, list), *i)).map(|(i, _)| i)
}

/// Is a stereo version wanted, given whether a multichannel one was found?
pub fn wants_stereo(found_multichannel: bool) -> bool {
    prefs().both || !found_multichannel
}

/// Are all versions being listed: while reading again for a refresh (see `every`), or
/// because the user asked for every version of each disc?
pub fn listing_every() -> bool {
    EVERY.with(|e| e.get()) || prefs().all
}

thread_local! {
    /// Set while a disc is read again for tracks already in a playlist: every version is
    /// listed, so each existing entry finds its own (the choices only decide what is added).
    static EVERY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with every version of each disc listed (see `EVERY`).
pub fn every<T>(f: impl FnOnce() -> T) -> T {
    let before = EVERY.with(|e| e.replace(true));
    let out = f();
    EVERY.with(|e| e.set(before));
    out
}

pub fn choose_with(p: &Prefs, versions: &[Format]) -> Vec<usize> {
    let best = |multi: bool, list: &[String]| {
        versions.iter().enumerate().filter(|(_, f)| f.multichannel() == multi).min_by_key(|(i, f)| (rank(f, list), *i)).map(|(i, _)| i)
    };
    let multi = best(true, &p.multi);
    let stereo = if p.both || multi.is_none() { best(false, &p.stereo) } else { None };
    multi.into_iter().chain(stereo).collect()
}

/// The disc images in the playlists (SACD and DVD-Audio ISOs, Blu-ray ISOs and folders).
pub fn library_discs() -> Vec<String> {
    let Some(c) = db() else { return Vec::new() };
    let Ok(mut st) = c.prepare("SELECT DISTINCT path FROM tracks WHERE subtrack > 0 ORDER BY path") else { return Vec::new() };
    let paths = st.query_map([], |r| r.get::<_, String>(0)).map(|rows| rows.flatten().collect::<Vec<_>>()).unwrap_or_default();
    paths.into_iter().filter(|p| p.to_ascii_lowercase().ends_with(".iso") || crate::bluray::is_folder_disc(p)).collect()
}

/// Read every version of each disc (its table of contents, not the audio), noting their
/// formats; `progress` gets the count read so far. Returns (read, could not be read).
pub fn scan(paths: &[String], progress: &(dyn Fn(usize) + Sync)) -> (usize, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let (done, failed) = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|sc| {
        for _ in 0..8 {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(p) = paths.get(i) else { return };
                if every(|| crate::decode::probe_disc(p)).is_err() {
                    failed.fetch_add(1, Ordering::Relaxed);
                }
                progress(done.fetch_add(1, Ordering::Relaxed) + 1);
            });
        }
    });
    (done.into_inner(), failed.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(label: &str) -> Format {
        Format::parse(label).unwrap()
    }

    #[test]
    fn labels_round_trip() {
        for l in ["MLP / 24bit / 96kHz / 5.1", "DST / 1bit / 2.82MHz / 5.0", "PCM / 16bit / 44.1kHz / 2.0", "AC-3 / lossy / 48kHz / 5.1", "DSD / 1bit / 5.64MHz / 2.0"] {
            assert_eq!(f(l).label(), l);
        }
        assert_eq!(f("DST / 1bit / 2.82MHz / 5.1").rate, 2_822_400);
        assert_eq!(Format::layout_of(6), (5, 1));
        assert!(!f("PCM / 24bit / 96kHz / 2.0").multichannel());
        assert!(f("PCM / 24bit / 48kHz / 2.1").multichannel());
    }

    #[test]
    fn choosing() {
        let v = vec![f("PCM / 24bit / 192kHz / 2.0"), f("DTS-HD MA / 24bit / 48kHz / 7.1"), f("TrueHD / 24bit / 48kHz / 7.1")];
        // Nothing ranked: barfoo's own order (TrueHD before DTS-HD MA); stereo only on request.
        let mut p = Prefs::default();
        assert_eq!(choose_with(&p, &v), vec![2]);
        p.both = true;
        assert_eq!(choose_with(&p, &v), vec![2, 0]);
        p.multi = vec!["DTS-HD MA / 24bit / 48kHz / 7.1".into()];
        assert_eq!(choose_with(&p, &v), vec![1, 0]);
        // A stream FFmpeg couldn't describe loses to one it could.
        let u = Format { codec: "TrueHD".into(), bits: 0, rate: 0, main: 0, lfe: 0 };
        assert_eq!(choose_with(&Prefs::default(), &[u.clone(), f("PCM / 24bit / 96kHz / 2.0")]), vec![1]);
        assert_eq!(u.label(), "TrueHD / details unknown");
        // No multichannel version: the stereo one anyway.
        p.both = false;
        assert_eq!(choose_with(&p, &[f("DSD / 1bit / 2.82MHz / 2.0")]), vec![0]);
    }

    #[test]
    fn lists() {
        let others = vec![f("MLP / 24bit / 96kHz / 4.0"), f("MLP / 24bit / 96kHz / 5.1"), f("PCM / 24bit / 96kHz / 2.0")];
        assert_eq!(ordered(&["MLP / 24bit / 96kHz / 4.0".into()], &others, true), vec!["MLP / 24bit / 96kHz / 4.0", "MLP / 24bit / 96kHz / 5.1"]);
        assert_eq!(ordered(&[], &others, false), vec!["PCM / 24bit / 96kHz / 2.0"]);
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Lists what each disc would add under a few choices:
    /// BARFOO_DISCS="iso;iso" cargo test isoformat::live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn what_gets_added() {
        crate::decode::init();
        let discs: Vec<String> = std::env::var("BARFOO_DISCS").unwrap().split(';').map(str::to_string).collect();
        let summary = |path: &str| {
            let tracks = crate::decode::probe(path).unwrap();
            let mut seen: Vec<String> = Vec::new();
            for t in &tracks {
                let s = format!("{} {}bit {}Hz {}ch", t.codec, t.bits, t.rate, t.channels);
                if !seen.contains(&s) {
                    seen.push(s);
                }
            }
            format!("{} tracks: {}", tracks.len(), seen.join(" + "))
        };
        for d in &discs {
            let name = std::path::Path::new(d).file_name().unwrap().to_string_lossy().into_owned();
            let all = every(|| crate::decode::probe_disc(d)).map(|t| t.len()).unwrap_or(0);
            println!("== {name} ({all} tracks in every version)");
            set_prefs(Prefs::default());
            println!("   multichannel only, nothing ranked: {}", summary(d));
            set_prefs(Prefs { both: true, ..Default::default() });
            println!("   both, nothing ranked:              {}", summary(d));
            // Rank the multichannel formats in reverse of barfoo's own order, to see the choice move.
            let fmts: Vec<Format> = every(|| crate::decode::probe_disc(d)).ok().map(|_| known()).unwrap_or_default();
            let mut rev = ordered(&[], &fmts, true);
            rev.reverse();
            let mut srev = ordered(&[], &fmts, false);
            srev.reverse();
            set_prefs(Prefs { both: true, multi: rev, stereo: srev, ..Default::default() });
            println!("   both, lists reversed:              {}", summary(d));
        }
    }
}

#[cfg(test)]
mod bd_check {
    /// With the saved choices, what each disc adds (one line per version):
    /// BARFOO_DISCS_FILE=<one disc per line> cargo test isoformat::bd_check -- --ignored --nocapture
    #[test]
    #[ignore]
    fn adds() {
        crate::decode::init();
        super::load();
        // BARFOO_BOTH=1 tries the tick box on, without saving it.
        if std::env::var("BARFOO_BOTH").is_ok() {
            super::set_prefs(super::Prefs { both: true, ..super::prefs() });
        }
        // BARFOO_CHOOSE=1 tries the lists with Load all tracks off, without saving it.
        if std::env::var("BARFOO_CHOOSE").is_ok() {
            super::set_prefs(super::Prefs { all: false, ..super::prefs() });
        }
        // BARFOO_ALL=1 tries Load all tracks, without saving it.
        if std::env::var("BARFOO_ALL").is_ok() {
            super::set_prefs(super::Prefs { all: true, ..super::prefs() });
        }
        let p = super::prefs();
        println!("choices: both={} multi[0]={:?} stereo[0]={:?}", p.both, p.multi.first(), p.stereo.first());
        for d in std::fs::read_to_string(std::env::var("BARFOO_DISCS_FILE").unwrap()).unwrap().lines().filter(|l| !l.is_empty()) {
            let name = std::path::Path::new(d).file_name().unwrap().to_string_lossy().into_owned();
            let name = if name == "index.bdmv" { d.split('/').rev().nth(2).unwrap_or(&name).to_string() } else { name };
            match crate::decode::probe_disc(d) {
                Ok(tracks) => {
                    let mut versions: Vec<(u32, usize, String, usize)> = Vec::new();
                    for t in &tracks {
                        // A version: a Blu-ray playlist's stream, a DVD-Audio title, an SACD area.
                        let (pl, si) = if crate::bluray::is_bluray(d) {
                            let (pl, si, _) = crate::bluray::locate(t.subtrack);
                            (pl, si)
                        } else {
                            (t.subtrack / 100, 0)
                        };
                        let desc = format!("{} {}bit {}Hz {}ch", t.codec, t.bits, t.rate, t.channels);
                        match versions.iter_mut().find(|v| v.0 == pl && v.1 == si) {
                            Some(v) => v.3 += 1,
                            None => versions.push((pl, si, desc, 1)),
                        }
                    }
                    let multi = versions.iter().filter(|v| !v.2.ends_with(" 2ch") && !v.2.ends_with(" 1ch")).count();
                    let stereo = versions.len() - multi;
                    println!("{name}: {multi} multichannel, {stereo} stereo");
                    for v in &versions {
                        println!("     playlist {:05} stream {}: {} ({} songs)", v.0, v.1, v.2, v.3);
                    }
                }
                Err(e) => println!("{name}: ERROR {e:#}"),
            }
        }
    }
}
