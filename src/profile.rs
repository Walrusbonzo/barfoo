//! What a DLNA device can play, found out by trying it (`barfoo profile`, or Settings > Test
//! formats). The formats tried are the ones in the user's own music: each distinct container,
//! codec, rate, depth and channel count is played from a randomly chosen track. Where the
//! device can't take a format, WAV versions are tried, best first, until one plays, so there is
//! always something to send. The result is kept per device in `dlna-profiles/` beside the
//! playlist database, and httpd.rs chooses how to send each track from it.
//!
//! Over the network a device only says that it is playing. Some accept formats they then play
//! as silence, or through the wrong speakers, which only a listener can tell: so each format
//! that seems to play is asked about, unless the test runs unattended.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::dlna::Renderer;
use crate::httpd::{Form, Server};
use crate::track::Track;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------
// Formats

/// A format as a device sees it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Format {
    /// File extension, with one spelling per container.
    pub container: String,
    /// FFmpeg's name for the codec.
    pub codec: String,
    /// FFmpeg's sample rate (DSD64 is 352800).
    pub rate: u32,
    /// 0 for lossy codecs, 1 for DSD.
    pub bits: u8,
    pub channels: u16,
}

fn extension(path: &str) -> String {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "aiff" => "aif".into(),
        "oga" => "ogg".into(),
        _ => ext,
    }
}

fn lossy(codec: &str) -> bool {
    ["mp3", "mp2", "aac", "vorbis", "opus", "musepack", "ac3", "eac3", "dts"].iter().any(|c| codec.starts_with(c))
        || (codec.starts_with("wma") && codec != "wmalossless")
}

fn dsd(codec: &str) -> bool {
    codec.starts_with("dsd") || codec == "dst"
}

impl Format {
    /// A track's own file, when the track is the whole of one.
    pub fn of(t: &Track) -> Option<Format> {
        let container = extension(&t.path);
        if t.subtrack != 0 || t.start > 0.0 || t.end > 0.0 || matches!(container.as_str(), "iso" | "cue" | "bdmv") {
            return None;
        }
        let bits = if dsd(&t.codec) { 1 } else if lossy(&t.codec) { 0 } else { t.bits };
        Some(Format { container, codec: t.codec.clone(), rate: t.rate, bits, channels: t.channels })
    }

    /// The WAV barfoo makes when it decodes for the device.
    pub fn wav(rate: u32, bits: u8, channels: u16) -> Format {
        Format { container: "wav".into(), codec: format!("pcm_s{bits}le"), rate, bits, channels }
    }

    /// The DSD64 DSF barfoo makes from SACD tracks and DST files.
    pub fn dsf(channels: u16) -> Format {
        Format { container: "dsf".into(), codec: "dsd_lsbf_planar".into(), rate: 352_800, bits: 1, channels }
    }

    /// The MIME type to offer it under; None when there is no usual one, so it is always decoded.
    pub fn mime(&self) -> Option<&'static str> {
        Some(match (self.container.as_str(), self.codec.as_str()) {
            ("flac", "flac") => "audio/flac",
            ("wav", c) if c.starts_with("pcm_") => "audio/wav",
            ("aif", c) if c.starts_with("pcm_") => "audio/aiff",
            ("m4a", "aac" | "alac") => "audio/x-m4a",
            ("m4a", "ac3" | "eac3") => "audio/mp4",
            ("mp3", "mp3") | ("mp2", "mp2") => "audio/mpeg",
            ("aac", "aac") => "audio/aac",
            ("ape", "ape") => "audio/x-monkeys-audio",
            ("ogg", "vorbis" | "opus" | "flac") | ("opus", "opus") => "audio/ogg",
            ("dsf" | "dff", c) if c.starts_with("dsd_") => "audio/dsd",
            ("wv", "wavpack") => "audio/x-wavpack",
            ("wma", c) if c.starts_with("wma") => "audio/x-ms-wma",
            ("ac3", "ac3") => "audio/ac3",
            ("eac3" | "ec3", "eac3") => "audio/eac3",
            ("dts", "dts") => "audio/vnd.dts",
            ("mka", _) => "audio/x-matroska",
            _ => return None,
        })
    }

    /// "FLAC | 96 kHz | 24 bit | 6 ch", "DSF | DSD64 | 2 ch".
    pub fn label(&self) -> String {
        let name = match self.container.as_str() {
            c if c == self.codec || self.codec.starts_with("pcm_") || dsd(&self.codec) => c.to_uppercase(),
            c => format!("{} in {}", self.codec.to_uppercase(), c.to_uppercase()),
        };
        let rate = if dsd(&self.codec) { format!("DSD{}", self.rate as u64 * 8 / 44100) } else { format!("{} kHz", self.rate as f64 / 1000.0) };
        let bits = if self.bits > 1 { format!(" | {} bit", self.bits) } else { String::new() };
        format!("{name} | {rate}{bits} | {} ch", self.channels)
    }
}

/// What a WAV is made to: the source's own format where the device plays that, or the nearest
/// to it that it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WavSpec {
    /// The source's rate is divided by a whole number to fit under this.
    pub max_rate: u32,
    /// 16 or 24, or 0 for the source's own (24 at most).
    pub bits: u8,
    /// Channels to send, or 0 for the source's own.
    pub channels: u16,
}

/// The WAVs a decoded source could be sent as, least loss first: its own channels, then more
/// (the extra ones silent), then fewer; at each, the highest rate and depth first.
fn wav_candidates(rate: u32, bits: u8, channels: u16) -> Vec<(Format, WavSpec)> {
    let more: &[u16] = match channels {
        1 => &[2],
        3..=5 => &[6],
        7 => &[8],
        _ => &[],
    };
    let fewer: &[u16] = match channels {
        0..=2 => &[],
        3..=6 => &[2],
        _ => &[6, 2],
    };
    let depths: &[u8] = if bits <= 16 { &[16, 24] } else { &[24, 16] };
    let mut all = Vec::new();
    for ch in std::iter::once(channels).chain(more.iter().copied()).chain(fewer.iter().copied()) {
        for divisor in 1..=16 {
            let r = rate / divisor;
            if divisor > 1 && (r < 32_000 || rate % divisor != 0) {
                continue;
            }
            for b in depths {
                all.push((Format::wav(r, *b, ch), WavSpec { max_rate: r, bits: *b, channels: if ch == channels { 0 } else { ch } }));
            }
        }
    }
    all
}

/// The plainest WAV a source can become: 16-bit stereo at no more than 48 kHz.
fn plain_wav(rate: u32, channels: u16) -> (Format, WavSpec) {
    let r = rate / rate.div_ceil(48_000).max(1);
    (Format::wav(r, 16, 2), WavSpec { max_rate: r, bits: 16, channels: if channels == 2 { 0 } else { 2 } })
}

// ---------------------------------------------------------------------------------------
// Profiles

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Plays,
    /// Accepted, but nothing was heard.
    Silent,
    /// Noise, or channels from the wrong speakers.
    Wrong,
    /// The device refused it, or took it and did not play.
    Refused,
}

impl Verdict {
    const ALL: [(Verdict, &'static str); 4] =
        [(Verdict::Plays, "plays"), (Verdict::Silent, "silent"), (Verdict::Wrong, "wrong"), (Verdict::Refused, "refused")];

    pub fn key(self) -> &'static str {
        Self::ALL.iter().find(|(v, _)| *v == self).unwrap().1
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub verdict: Verdict,
    /// A listener said so (not only the device).
    pub heard: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Profile {
    /// The device's unique id (UDN), and its name when it was tested.
    pub id: String,
    pub name: String,
    pub formats: BTreeMap<Format, Found>,
}

impl Profile {
    /// Does the device play this? As tested; for a format that was not, yes when the same
    /// thing at an equal or higher rate and depth plays.
    pub fn plays(&self, f: &Format) -> bool {
        match self.formats.get(f) {
            Some(found) => found.verdict == Verdict::Plays,
            None => self.follows(f, false),
        }
    }

    /// Does the same thing, with the same number of channels, play at an equal or higher rate and
    /// depth? With `heard`, only what a
    /// listener confirmed counts.
    fn follows(&self, f: &Format, heard: bool) -> bool {
        // WAVs of different depths are different codecs to FFmpeg, but one thing to a device.
        let same = |a: &Format| a.codec == f.codec || (f.container == "wav" && a.codec.starts_with("pcm_s") && f.codec.starts_with("pcm_s"));
        self.formats.iter().any(|(a, found)| {
            found.verdict == Verdict::Plays && (found.heard || !heard) && a.container == f.container && same(a) && a.channels == f.channels && a.rate >= f.rate && a.bits >= f.bits
        })
    }

    /// How to send a source decoded to this format. Plain 16-bit stereo when nothing closer is
    /// known to play.
    pub fn wav(&self, rate: u32, bits: u8, channels: u16) -> WavSpec {
        wav_candidates(rate, bits, channels)
            .into_iter()
            .find(|(f, _)| self.plays(f))
            .map(|(_, spec)| spec)
            .unwrap_or_else(|| plain_wav(rate, channels).1)
    }

    fn to_json(&self) -> Value {
        let formats: Vec<Value> = self
            .formats
            .iter()
            .map(|(f, r)| {
                json!({ "container": f.container, "codec": f.codec, "rate": f.rate, "bits": f.bits, "channels": f.channels,
                        "result": r.verdict.key(), "heard": r.heard })
            })
            .collect();
        json!({ "id": self.id, "name": self.name, "formats": formats })
    }

    fn from_json(v: &Value) -> Option<Profile> {
        let text = |v: &Value, k: &str| v[k].as_str().map(str::to_string);
        let mut p = Profile { id: text(v, "id")?, name: text(v, "name").unwrap_or_default(), formats: BTreeMap::new() };
        for f in v["formats"].as_array()? {
            let result = f["result"].as_str()?;
            let Some((verdict, _)) = Verdict::ALL.iter().find(|(_, k)| *k == result) else { continue };
            let format = Format {
                container: text(f, "container")?,
                codec: text(f, "codec")?,
                rate: f["rate"].as_u64()? as u32,
                bits: f["bits"].as_u64()? as u8,
                channels: f["channels"].as_u64()? as u16,
            };
            // No PCM is this fast: a profile file can hold DSD from WavPack, sent as 176.4 kHz,
            // under the DSD's own rate. Such an entry is left out.
            if format.container == "wav" && format.rate >= 1_411_200 {
                continue;
            }
            p.formats.insert(format, Found { verdict: *verdict, heard: f["heard"].as_bool().unwrap_or(false) });
        }
        Some(p)
    }

    fn file(id: &str) -> PathBuf {
        let name: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
        crate::config::data_dir().join("dlna-profiles").join(format!("{name}.json"))
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::file(&self.id);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Written beside it and renamed, so a failed write never leaves half a file.
        let tmp = path.with_extension("new");
        std::fs::write(&tmp, serde_json::to_string_pretty(&self.to_json())?)?;
        std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))?;
        *CACHE.write().unwrap() = None;
        Ok(())
    }
}

type Loaded = HashMap<String, Option<Arc<Profile>>>;
static CACHE: RwLock<Option<Loaded>> = RwLock::new(None);

/// The profile of a device, if it has been tested.
pub fn load(id: &str) -> Option<Arc<Profile>> {
    if let Some(p) = CACHE.read().unwrap().as_ref().and_then(|c| c.get(id)) {
        return p.clone();
    }
    let p = std::fs::read_to_string(Profile::file(id))
        .ok()
        .and_then(|t| Profile::from_json(&serde_json::from_str(&t).ok()?))
        .map(Arc::new);
    CACHE.write().unwrap().get_or_insert_default().insert(id.to_string(), p.clone());
    p
}

// ---------------------------------------------------------------------------------------
// The formats in the user's music

/// Tracks that reach a device the same way.
pub struct Group {
    /// The file as it is, when there is a MIME type for it.
    native: Option<Format>,
    /// Channels of the DSF that barfoo can make of it.
    dsf: Option<u16>,
    /// (rate, bits, channels) once decoded.
    pcm: (u32, u8, u16),
    label: String,
    tracks: Vec<Track>,
}

impl Group {
    pub fn describe(&self) -> String {
        format!("{} ({} track{})", self.label, self.tracks.len(), if self.tracks.len() == 1 { "" } else { "s" })
    }
}

/// What a track decodes to, going by its details in the playlist.
fn decoded(t: &Track) -> (u32, u8, u16) {
    if dsd(&t.codec) || t.is_dsd_wavpack() {
        let rate = if t.rate % 44100 == 0 { crate::config::DSD_PCM_RATE } else { 192_000 };
        return (rate, 24, t.channels);
    }
    (t.rate, if !lossy(&t.codec) && (1..=16).contains(&t.bits) { 16 } else { 24 }, t.channels)
}

fn group(tracks: Vec<Track>) -> Vec<Group> {
    type Key = (Option<Format>, Option<u16>, (u32, u8, u16));
    let mut groups: BTreeMap<Key, Group> = BTreeMap::new();
    for t in tracks {
        if t.rate == 0 || t.channels == 0 {
            continue;
        }
        let native = Format::of(&t);
        let wide = if t.channels == 2 { 2 } else { 6 };
        let dsf = match extension(&t.path).as_str() {
            "iso" if dsd(&t.codec) && (2..=6).contains(&t.channels) => Some(wide),
            "dff" if t.codec == "dst" && (2..=6).contains(&t.channels) => Some(wide),
            "wv" if t.is_dsd_wavpack() && t.rate == 352_800 && (2..=6).contains(&t.channels) => Some(wide),
            "dsf" | "dff" if t.rate == 352_800 && (3..=5).contains(&t.channels) => Some(6),
            _ => None,
        };
        let pcm = decoded(&t);
        let g = groups.entry((native.clone(), dsf, pcm)).or_insert_with(|| {
            let label = match &native {
                Some(f) => f.label(),
                None if dsf.is_some() => format!("SACD | DSD64 | {} ch", t.channels),
                None => format!("{} from a disc image or cue sheet | {} kHz | {} bit | {} ch", t.codec.to_uppercase(), pcm.0 as f64 / 1000.0, pcm.1, pcm.2),
            };
            Group { native: native.filter(|f| f.mime().is_some()), dsf, pcm, label, tracks: Vec::new() }
        });
        g.tracks.push(t);
    }
    groups.into_values().collect()
}

/// The most demanding first, so that what follows from them can be left out.
fn best_first(groups: &mut [Group]) {
    let demand = |g: &Group| g.native.as_ref().map_or((g.pcm.0, g.pcm.1), |f| (f.rate.max(g.pcm.0), f.bits.max(g.pcm.1)));
    groups.sort_by_key(|g| std::cmp::Reverse(demand(g)));
}

/// Every distinct format in the playlists, going by what the database says of each track, or in
/// the library folders when the playlists are empty. Whether a file is still there is left to
/// `Tester::pick`: asking about every one takes minutes on a network share. `progress` gets the
/// number found so far, and returns false to stop early.
pub fn survey(progress: &dyn Fn(usize) -> bool) -> Result<Vec<Group>> {
    let db = crate::db::Db::open()?;
    let mut tracks: Vec<Track> = Vec::new();
    let mut seen = HashSet::new();
    for (id, _) in db.playlists()? {
        tracks.extend(db.tracks(id)?.into_iter().filter(|t| seen.insert((t.path.clone(), t.subtrack, t.start.to_bits()))));
        if !progress(tracks.len()) {
            return Ok(Vec::new());
        }
    }
    if tracks.is_empty() {
        let (tx, rx) = std::sync::mpsc::channel();
        let scan = crate::scan::spawn(crate::config::library(), (), tx);
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok((_, batch)) => tracks.extend(batch),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if !progress(tracks.len().max(scan.found.load(Ordering::Relaxed))) {
                return Ok(Vec::new());
            }
        }
    }
    Ok(group(tracks))
}

// ---------------------------------------------------------------------------------------
// Testing

/// What the test is doing, for the window or the terminal.
pub enum Step {
    /// The device was found; tracks looked at so far.
    Survey(usize),
    /// The device, and how many formats there are.
    Start(String, usize),
    /// Format number (0: the first check), the format being sent, what it is made from, the file,
    /// and why it is tried, when that needs saying.
    Testing { n: usize, label: String, sending: String, track: String, note: String },
    /// It seems to play: waits for an `Answer`.
    Ask,
    Result(String, Found),
    /// Finished or stopped, with a summary.
    Done(String),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Plays,
    Silent,
    Wrong,
    /// Play it once more.
    Again,
    /// Go further into the track, past a quiet start.
    Ahead,
    /// Leave this format untested.
    Skip,
    Stop,
}

impl Answer {
    /// As the companion app names them. Stopping has a call of its own.
    pub fn from_key(k: &str) -> Option<Answer> {
        Some(match k {
            "plays" => Answer::Plays,
            "silent" => Answer::Silent,
            "wrong" => Answer::Wrong,
            "again" => Answer::Again,
            "ahead" => Answer::Ahead,
            "skip" => Answer::Skip,
            _ => return None,
        })
    }
}

pub struct Options {
    /// The device to test. None: the one the settings name, or the first found when they
    /// name none.
    pub device: Option<crate::dlna::Device>,
    /// Ask about each format that seems to play.
    pub ask: bool,
    /// Test everything again, not only what is new.
    pub fresh: bool,
    /// Leave out what follows from a better version of the same format playing, and more than
    /// 8 channels.
    pub quick: bool,
}

/// Run the whole test, reporting through `tx`. Dropping the other end of `answers` stops it.
pub fn run(o: Options, tx: Sender<Step>, answers: Receiver<Answer>) {
    let last = match test_all(&o, &tx, &answers) {
        Ok(summary) => Step::Done(summary),
        Err(e) => Step::Failed(format!("{e:#}")),
    };
    let _ = tx.send(last);
}

fn test_all(o: &Options, tx: &Sender<Step>, answers: &Receiver<Answer>) -> Result<String> {
    let device = match &o.device {
        Some(d) => crate::dlna::find(d)?,
        None => {
            let wanted = crate::config::dlna_renderer();
            let found = crate::dlna::discover(&wanted)?;
            // `discover` settles for any device; a test must not land on the wrong one.
            if !found.matches(&wanted) {
                bail!("no DLNA device called \"{wanted}\" answered (found {})", found.name);
            }
            found
        }
    };
    if matches!(device.state()?.as_str(), "PLAYING" | "TRANSITIONING" | "PAUSED_PLAYBACK") {
        bail!("{} is playing something, or paused: stop it first", device.label());
    }
    let stopped = std::cell::Cell::new(false);
    let go_on = |n| {
        let _ = tx.send(Step::Survey(n));
        if matches!(answers.try_recv(), Ok(Answer::Stop) | Err(TryRecvError::Disconnected)) {
            stopped.set(true);
        }
        !stopped.get()
    };
    let mut groups = if go_on(0) { survey(&go_on)? } else { Vec::new() };
    if o.quick {
        // Beyond 7.1 is for studios: such files are mixed down without asking.
        groups.retain(|g| g.pcm.2 <= 8);
        best_first(&mut groups);
    }
    if stopped.get() {
        return Ok("Stopped: nothing was tested.".into());
    }
    if groups.is_empty() {
        bail!("no music found in the playlists or library folders");
    }
    let _ = tx.send(Step::Start(device.label(), groups.len()));
    let profile = load(&device.id).filter(|_| !o.fresh).map(|p| (*p).clone()).unwrap_or_default();
    let profile = Profile { id: device.id.clone(), name: device.name.clone(), ..profile };
    let server = crate::httpd::shared()?;
    let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
    let mut t = Tester { o, tx, answers, device, server, profile, n: 0, seed, stopped: false, skipped: HashSet::new() };
    let outcome = t.all(&groups);
    let _ = t.device.stop();
    outcome?;
    let plays = t.profile.formats.values().filter(|f| f.verdict == Verdict::Plays).count();
    let state = if t.stopped { "Stopped: what was tested is kept, and the next test carries on from here." } else { "Finished." };
    Ok(format!("{state} {} formats tested on {}, {plays} of them play.", t.profile.formats.len(), t.device.label()))
}

enum Heard {
    Verdict(Found),
    Skipped,
}

struct Tester<'a> {
    o: &'a Options,
    tx: &'a Sender<Step>,
    answers: &'a Receiver<Answer>,
    device: Renderer,
    server: Arc<Server>,
    profile: Profile,
    n: usize,
    seed: u64,
    stopped: bool,
    /// Formats the listener skipped: not to be asked again when other music leads to them too.
    skipped: HashSet<Format>,
}

/// What is said about a track while it plays: see `Step::Testing`.
#[derive(Clone, Copy)]
struct Words<'a> {
    sending: &'a str,
    note: &'a str,
}

/// How long a device gets to start playing, and how many seconds of a track count as playing.
const START: Duration = Duration::from_secs(15);
const PLAYED: f64 = 2.5;
/// How many tracks of a group to look for before taking it that its files have gone.
const LOOK: usize = 200;

/// Where "ahead" goes from `at`: a quarter of the track on, and round to the start when that
/// leaves little to hear.
fn further(at: f64, duration: f64) -> f64 {
    let to = at + duration / 4.0;
    if to + 10.0 < duration { to } else { 0.0 }
}

impl Tester<'_> {
    fn all(&mut self, groups: &[Group]) -> Result<()> {
        self.baseline(groups)?;
        for (i, g) in groups.iter().enumerate() {
            if self.stopped {
                break;
            }
            self.n = i + 1;
            self.group(g)?;
        }
        Ok(())
    }

    /// Up to `n` random tracks of a group, longer ones first (short ones give little to hear).
    fn pick(&mut self, tracks: &[Track], n: usize) -> Vec<Arc<Track>> {
        let mut order: Vec<&Track> = tracks.iter().collect();
        for i in (1..order.len()).rev() {
            self.seed ^= self.seed << 13;
            self.seed ^= self.seed >> 7;
            self.seed ^= self.seed << 17;
            order.swap(i, (self.seed % (i as u64 + 1)) as usize);
        }
        order.sort_by_key(|t| t.duration < 20.0);
        // A DTS-CD rip says it is 16-bit PCM and is not: no test of that format.
        // Files that have gone (an unplugged disk, a moved folder) can't be tried.
        let there = order.into_iter().take(LOOK).filter(|t| crate::vfs::exists(&t.path));
        there.filter(|t| !crate::httpd::disguised_dts(t)).take(n).map(|t| Arc::new(t.clone())).collect()
    }

    /// Plain 16-bit stereo WAV first. Any device plays that, so when it doesn't the trouble is
    /// elsewhere, and every other result would be wrong too.
    fn baseline(&mut self, groups: &[Group]) -> Result<()> {
        let mut tracks: Vec<Arc<Track>> = Vec::new();
        for g in groups.iter().filter(|g| g.pcm.2 == 2).chain(groups) {
            tracks.extend(self.pick(&g.tracks, 1));
            if tracks.len() >= 2 {
                break;
            }
        }
        if tracks.is_empty() {
            bail!("none of the music files tried could be found: is the disk or network share they are on connected?");
        }
        let mut tried = false;
        for track in &tracks {
            let Ok(dec) = crate::decode::Decoder::open(&track.path, track.subtrack) else { continue };
            let (format, spec) = plain_wav(dec.fmt.rate, dec.fmt.channels);
            drop(dec);
            let known = self.profile.formats.get(&format).is_some_and(|f| f.verdict == Verdict::Plays && (f.heard || !self.o.ask));
            let words = Words { sending: "a plain WAV made by barfoo", note: "First check: any device should play this" };
            let played = self.play(track, Form::Wav(spec), words, &format)?;
            if self.stopped {
                return Ok(());
            }
            // barfoo couldn't read this track: the next one.
            let Some((plays, fetched)) = played else { continue };
            tried = true;
            if !fetched {
                bail!("{} never fetched the music from this computer: a firewall may be blocking barfoo (TCP port {})", self.device.label(), self.server.port);
            }
            if !plays {
                continue;
            }
            if !known {
                match self.ask(track, Form::Wav(spec), words, &format)? {
                    Heard::Skipped => {}
                    Heard::Verdict(f) if f.verdict != Verdict::Plays => {
                        bail!("plain 16-bit stereo was not heard properly: check the device's volume and speakers, then test again")
                    }
                    Heard::Verdict(f) => self.record(&format, f)?,
                }
            }
            return Ok(());
        }
        if !tried {
            bail!("barfoo couldn't read the music files it picked, so nothing was tested: is the disk or network share they are on connected?");
        }
        bail!("{} did not play even plain 16-bit stereo WAV, so nothing else was tested", self.device.label())
    }

    /// Find a way to send a group: as it is, as DSF, or as the best WAV that plays.
    fn group(&mut self, g: &Group) -> Result<()> {
        if let Some(f) = &g.native {
            if self.settle(g, f, Form::Original)? {
                return Ok(());
            }
        }
        if let Some(ch) = g.dsf {
            if self.settle(g, &Format::dsf(ch), Form::Dsf)? {
                return Ok(());
            }
        }
        // By what the decoder really gives, as `Server::choose` goes by: the details in the playlist
        // can say otherwise (DSD in WavPack).
        let pcm = self.pick(&g.tracks, 1).first().and_then(|t| crate::httpd::wav_source(t).ok()).unwrap_or(g.pcm);
        for (f, spec) in wav_candidates(pcm.0, pcm.1, pcm.2) {
            if self.settle(g, &f, Form::Wav(spec))? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Test one format, unless it is known already. True when the group needs no more tests.
    fn settle(&mut self, g: &Group, f: &Format, form: Form) -> Result<bool> {
        if self.stopped || self.skipped.contains(f) {
            return Ok(true);
        }
        if let Some(found) = self.profile.formats.get(f) {
            // A device's own word is worth asking about when someone is there to listen.
            if found.heard || found.verdict != Verdict::Plays || !self.o.ask {
                return Ok(found.verdict == Verdict::Plays);
            }
        }
        if self.o.quick && self.profile.follows(f, self.o.ask) {
            return Ok(true);
        }
        // A second track before giving up on a format: the first may be damaged, or quiet.
        let sending = match form {
            Form::Original => "the original file".to_string(),
            _ => format!("a version made by barfoo from {}", g.label),
        };
        let mut last = None;
        for track in self.pick(&g.tracks, 2) {
            let note = match last {
                Some(Found { verdict: Verdict::Silent, .. }) => "You heard nothing: checking with another track",
                Some(Found { verdict: Verdict::Wrong, .. }) => "That sounded wrong: checking with another track",
                Some(_) => "That was refused: checking with another track",
                None => "",
            };
            let words = Words { sending: &sending, note };
            let played = self.play(&track, form, words, f)?;
            if self.stopped {
                return Ok(true);
            }
            // barfoo couldn't make or read this track: no verdict from it.
            let Some((plays, _)) = played else { continue };
            let found = if plays {
                match self.ask(&track, form, words, f)? {
                    Heard::Skipped => {
                        self.skipped.insert(f.clone());
                        return Ok(true);
                    }
                    Heard::Verdict(v) => v,
                }
            } else {
                Found { verdict: Verdict::Refused, heard: false }
            };
            last = Some(found);
            if found.verdict == Verdict::Plays {
                break;
            }
        }
        let Some(found) = last else { return Ok(false) };
        self.record(f, found)?;
        Ok(found.verdict == Verdict::Plays)
    }

    fn record(&mut self, f: &Format, found: Found) -> Result<()> {
        self.profile.formats.insert(f.clone(), found);
        self.profile.save()?;
        let _ = self.tx.send(Step::Result(f.label(), found));
        Ok(())
    }

    /// Has the user stopped the test?
    fn check_stop(&mut self) -> bool {
        match self.answers.try_recv() {
            Ok(Answer::Stop) | Err(TryRecvError::Disconnected) => self.stopped = true,
            _ => {}
        }
        self.stopped
    }

    /// Send a track and watch the device: (whether it plays, whether it fetched the data). None
    /// when barfoo couldn't make the track in this form or read it, which says nothing about
    /// the device. An error means contact was lost, which says nothing about the format.
    fn play(&mut self, track: &Arc<Track>, form: Form, words: Words, f: &Format) -> Result<Option<(bool, bool)>> {
        let _ = self.tx.send(Step::Testing { n: self.n, label: f.label(), sending: words.sending.into(), track: track.path.clone(), note: words.note.into() });
        let Some(p) = self.server.publish_as(track, form) else { return Ok(None) };
        let (plays, fetched) = self.watch(track, &p)?;
        Ok((plays || !self.server.unreadable(&p.path)).then_some((plays, fetched)))
    }

    /// Have the device play a published track: (whether it plays, whether it fetched the data).
    fn watch(&mut self, track: &Arc<Track>, p: &crate::httpd::Published) -> Result<(bool, bool)> {
        let _ = self.device.stop();
        let url = format!("http://{}:{}{}", self.device.local_ip, self.server.port, p.path);
        let sent = self
            .device
            .set_uri(false, &url, p.mime, p.features, &track.display_title(), &track.artist, &track.album, track.duration)
            .and_then(|_| self.device.play());
        if sent.is_err() {
            self.device.state().map_err(|e| anyhow!("lost contact with {}: {e:#}", self.device.label()))?;
            return Ok((false, self.server.fetched(&p.path)));
        }
        let started = Instant::now();
        let (mut playing, mut from, mut unanswered) = (None::<Instant>, 0.0, 0);
        loop {
            std::thread::sleep(Duration::from_millis(400));
            if self.check_stop() {
                return Ok((false, true));
            }
            // barfoo couldn't read the track: nothing more to wait for.
            if playing.is_none() && self.server.unreadable(&p.path) {
                return Ok((false, true));
            }
            let fetched = self.server.fetched(&p.path);
            let (state, pos) = match (self.device.state(), self.device.position()) {
                (Ok(s), Ok(p)) => (s, p.secs),
                _ => {
                    unanswered += 1;
                    if unanswered >= 5 {
                        bail!("lost contact with {}", self.device.label());
                    }
                    continue;
                }
            };
            unanswered = 0;
            match state.as_str() {
                "PLAYING" => {
                    let since = *playing.get_or_insert_with(|| {
                        from = pos;
                        Instant::now()
                    });
                    // Some devices don't report a position: playing on for a while will do.
                    if fetched && (pos - from >= PLAYED || (pos == 0.0 && since.elapsed() > Duration::from_secs(8))) {
                        return Ok((true, true));
                    }
                }
                "STOPPED" | "NO_MEDIA_PRESENT" => {
                    // A very short track may be over already.
                    if let Some(since) = playing {
                        return Ok((fetched && since.elapsed().as_secs_f64() + 1.5 >= track.duration, fetched));
                    }
                    if started.elapsed() > Duration::from_secs(5) {
                        return Ok((false, fetched));
                    }
                }
                _ => {}
            }
            if started.elapsed() > START {
                return Ok((false, fetched));
            }
        }
    }

    /// Ask the listener about the track now playing.
    fn ask(&mut self, track: &Arc<Track>, form: Form, words: Words, f: &Format) -> Result<Heard> {
        if !self.o.ask {
            return Ok(Heard::Verdict(Found { verdict: Verdict::Plays, heard: false }));
        }
        loop {
            if self.stopped {
                return Ok(Heard::Skipped);
            }
            let _ = self.tx.send(Step::Ask);
            let verdict = match self.answers.recv() {
                Ok(Answer::Plays) => Verdict::Plays,
                Ok(Answer::Silent) => Verdict::Silent,
                Ok(Answer::Wrong) => Verdict::Wrong,
                Ok(Answer::Skip) => return Ok(Heard::Skipped),
                Ok(Answer::Again) => {
                    self.play(track, form, words, f)?;
                    continue;
                }
                // Only when asked for: a seek makes the device stop and start again, with a pop.
                Ok(Answer::Ahead) => {
                    let to = further(self.device.position().map_or(0.0, |p| p.secs), track.duration);
                    let moved = self.device.seek(to).is_ok();
                    std::thread::sleep(Duration::from_millis(1200));
                    if !moved || self.device.state().is_ok_and(|s| s == "STOPPED" || s == "NO_MEDIA_PRESENT") {
                        self.play(track, form, words, f)?;
                    }
                    continue;
                }
                Ok(Answer::Stop) | Err(_) => {
                    self.stopped = true;
                    continue;
                }
            };
            return Ok(Heard::Verdict(Found { verdict, heard: true }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(list: &[(Format, Verdict)]) -> Profile {
        let formats = list.iter().map(|(f, v)| (f.clone(), Found { verdict: *v, heard: true })).collect();
        Profile { id: "uuid:1".into(), name: "Amp".into(), formats }
    }

    fn flac(rate: u32, bits: u8, channels: u16) -> Format {
        Format { container: "flac".into(), codec: "flac".into(), rate, bits, channels }
    }

    #[test]
    fn untested_formats_follow_better_ones() {
        let p = profile(&[(flac(96_000, 24, 2), Verdict::Plays), (flac(48_000, 16, 2), Verdict::Silent)]);
        assert!(p.plays(&flac(44_100, 16, 2)));
        assert!(p.follows(&flac(44_100, 16, 2), true));
        // Its own result counts for more than a better format's.
        assert!(!p.plays(&flac(48_000, 16, 2)));
        assert!(!p.plays(&flac(192_000, 24, 2)));
        assert!(!p.plays(&flac(96_000, 24, 6)));
        // Nor does anything follow for fewer channels: surround playing says nothing of stereo.
        let p = profile(&[(flac(192_000, 24, 6), Verdict::Plays)]);
        assert!(p.follows(&flac(96_000, 24, 6), true));
        assert!([1, 2, 4, 5].iter().all(|ch| !p.plays(&flac(96_000, 24, *ch))));
    }

    #[test]
    fn wav_loses_as_little_as_it_can() {
        let spec = |max_rate, bits, channels| WavSpec { max_rate, bits, channels };
        let p = profile(&[(Format::wav(96_000, 24, 2), Verdict::Plays), (Format::wav(48_000, 24, 6), Verdict::Plays)]);
        assert_eq!(p.wav(96_000, 24, 2), spec(96_000, 24, 0));
        assert_eq!(p.wav(44_100, 16, 2), spec(44_100, 16, 0));
        // Divided down by a whole number: 192 to 96, and 176.4 to 88.2, not to 96.
        assert_eq!(p.wav(192_000, 24, 2), spec(96_000, 24, 0));
        assert_eq!(p.wav(176_400, 24, 2), spec(88_200, 24, 0));
        // 5.0 is padded to 5.1 rather than mixed down; 7.1 is mixed down to it.
        assert_eq!(p.wav(48_000, 24, 5), spec(48_000, 24, 6));
        assert_eq!(p.wav(96_000, 24, 8), spec(48_000, 24, 6));
        // Nothing known: plain stereo.
        assert_eq!(profile(&[]).wav(192_000, 24, 6), spec(48_000, 16, 2));
        assert_eq!(profile(&[]).wav(44_100, 16, 2), spec(44_100, 16, 0));
    }

    #[test]
    fn ahead_stays_in_the_track() {
        assert_eq!(further(5.0, 200.0), 55.0);
        assert_eq!(further(150.0, 200.0), 0.0);
        assert_eq!(further(3.0, 8.0), 0.0);
    }

    #[test]
    fn impossible_wavs_are_dropped() {
        // A profile file with a WAV at a DSD rate, from a TA-AN1000: 352.8 kHz must come down to
        // 176.4, not go out as 16 bit because of the misnamed one.
        let p = profile(&[
            (Format::wav(1_411_200, 16, 2), Verdict::Plays),
            (Format::wav(352_800, 24, 2), Verdict::Silent),
            (Format::wav(384_000, 24, 2), Verdict::Silent),
            (Format::wav(192_000, 24, 2), Verdict::Plays),
        ]);
        let p = Profile::from_json(&p.to_json()).unwrap();
        assert_eq!(p.formats.len(), 3);
        assert_eq!(p.wav(352_800, 24, 2), WavSpec { max_rate: 176_400, bits: 24, channels: 0 });
        assert_eq!(p.wav(384_000, 24, 2), WavSpec { max_rate: 192_000, bits: 24, channels: 0 });
    }

    #[test]
    fn profiles_round_trip() {
        let p = profile(&[(flac(96_000, 24, 2), Verdict::Plays), (Format::dsf(6), Verdict::Wrong), (Format::wav(44_100, 16, 2), Verdict::Refused)]);
        assert_eq!(Profile::from_json(&p.to_json()), Some(p));
    }

    #[test]
    fn tracks_group_by_format() {
        let t = |path: &str, codec: &str, rate, bits, channels, subtrack| Track {
            path: path.into(),
            codec: codec.into(),
            rate,
            bits,
            channels,
            subtrack,
            ..Default::default()
        };
        let g = group(vec![
            t("/a.flac", "flac", 44_100, 16, 2, 0),
            t("/b.FLAC", "flac", 44_100, 16, 2, 0),
            t("/c.flac", "flac", 96_000, 24, 2, 0),
            t("/d.iso", "dst", 2_822_400, 1, 5, 1001),
            t("/e.tak", "tak", 44_100, 16, 2, 0),
            Track { end: 60.0, ..t("/a.flac", "flac", 44_100, 16, 2, 0) },
        ]);
        assert_eq!(g.len(), 5);
        let mut g = g;
        best_first(&mut g);
        assert!(g[0].dsf.is_some() && g[1].pcm == (96_000, 24, 2));
        assert!(g.iter().any(|g| g.tracks.len() == 2 && g.native.is_some()));
        assert!(g.iter().any(|g| g.dsf == Some(6) && g.native.is_none()));
        // TAK has no MIME type, so it is never offered as it is. Nor is part of a file.
        assert!(g.iter().all(|g| g.native.as_ref().is_none_or(|f| f.codec != "tak")));
        assert_eq!(g.iter().filter(|g| g.native.is_none() && g.dsf.is_none()).count(), 2);
    }
}
