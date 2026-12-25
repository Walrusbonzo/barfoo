//! Playback thread: feeds the output device with the queue, decoded ahead of it (see `ahead`), or hands
//! the tracks to a DLNA renderer or the companion app's phone to play. Consecutive tracks with the same PCM
//! format share one open device stream, which is what makes playback gapless.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::ahead::{Ahead, Opening};
use crate::output::DeviceOut;
use crate::track::Track;
use crate::dlna::Renderer;
use crate::httpd::{Quality, Server};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};
use std::sync::{Arc, Mutex};

pub type Queue = Arc<Mutex<Vec<Arc<Track>>>>;

pub enum Cmd {
    Play(usize),
    TogglePause,
    Stop,
    Seek(f64),
    Next,
    Prev,
    /// Switch output. Stops playback, except that a switch to the phone carries on there.
    Output(Out),
    /// The renderer the DLNA output plays on (until then, the one the settings name).
    Renderer(crate::dlna::Device),
    /// Play the queue in random order (each track once) instead of top to bottom.
    Shuffle(bool),
    /// ReplayGain on playback (System output only). Takes effect at once.
    ReplayGain(Gain),
    /// Stop now, dropping buffered audio (and stopping the renderer), then answer.
    Quit(Sender<()>),
    /// The amp's own volume (0-100) and mute, over the network (DLNA output only).
    Volume(u32),
    Mute(bool),
    /// The queue was reordered: the playing track is now at this index.
    Current(usize),
    /// The queue changed and the playing track is no longer in it: it plays on, and the track
    /// that took its place, which plays next, is at this index.
    Gone(usize),
    /// The companion app that the phone output plays on, and the quality it asked for.
    /// Restarts the playing track (where it was) when the phone output is playing.
    PhoneTarget { client: String, quality: Quality },
    /// The phone's report on stream `gen`: where it is, and whether it is playing, paused,
    /// has reached the end, or failed.
    PhoneReport { client: String, gen: u64, position: f64, state: PhoneState },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PhoneState {
    Playing,
    Paused,
    /// Still loading the stream.
    Loading,
    Ended,
    Failed,
}

impl PhoneState {
    pub fn from_key(k: &str) -> Option<PhoneState> {
        Some(match k {
            "playing" => PhoneState::Playing,
            "paused" => PhoneState::Paused,
            "loading" => PhoneState::Loading,
            "ended" => PhoneState::Ended,
            "error" => PhoneState::Failed,
            _ => return None,
        })
    }
}

/// What the phone output's app should be playing: shown to it in the remote API's state.
#[derive(Clone, Debug, PartialEq)]
pub struct PhoneStream {
    /// The app this stream is for; other apps ignore it.
    pub client: String,
    /// Changes whenever the app must load something new (another track, or a seek).
    pub gen: u64,
    /// Port and path (with any `?start=`) of the stream on this machine.
    pub port: u16,
    pub path: String,
    /// Where in the track the stream is to start, seconds.
    pub start: f64,
    /// The app can seek inside the stream itself; otherwise `start` is where it begins.
    pub seekable: bool,
    pub quality: Quality,
}

/// ReplayGain playback mode, as foobar2000's "source mode".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Gain {
    Off,
    Track,
    Album,
    /// Album gain playing in order, track gain on shuffle.
    Auto,
}

impl Gain {
    pub const ALL: [Gain; 4] = [Gain::Off, Gain::Track, Gain::Album, Gain::Auto];

    pub fn key(self) -> &'static str {
        match self {
            Gain::Off => "off",
            Gain::Track => "track",
            Gain::Album => "album",
            Gain::Auto => "auto",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Gain::Off => "ReplayGain off",
            Gain::Track => "ReplayGain: track",
            Gain::Album => "ReplayGain: album",
            Gain::Auto => "ReplayGain: by order",
        }
    }

    pub fn from_key(k: &str) -> Option<Gain> {
        Gain::ALL.into_iter().find(|g| g.key() == k)
    }
}

/// Where the audio goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Out {
    /// Exclusive, bit-perfect device with bitstream passthrough: the ALSA HDMI device, or
    /// WASAPI exclusive mode on Windows.
    Hdmi,
    /// The system's sound server (PipeWire; shared mode on Windows; Android's mixer), which
    /// converts rate, channels and format for the sink.
    PipeWire,
    /// The network renderer.
    Dlna,
    /// The phone running the companion app that chose it: it plays a stream from us.
    Phone,
}

impl Out {
    pub const ALL: [Out; 4] = [Out::PipeWire, Out::Hdmi, Out::Dlna, Out::Phone];

    pub fn key(self) -> &'static str {
        match self {
            Out::Hdmi => "hdmi",
            Out::PipeWire => "pipewire",
            Out::Dlna => "dlna",
            Out::Phone => "phone",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Out::Hdmi if cfg!(windows) => "Exclusive (bit-perfect)",
            Out::Hdmi => "HDMI (bit-perfect)",
            Out::PipeWire if cfg!(windows) => "System (Windows)",
            Out::PipeWire if cfg!(target_os = "android") => "System (Android)",
            Out::PipeWire => "System (PipeWire)",
            Out::Dlna => "DLNA amp",
            Out::Phone => "Phone (barfoo app)",
        }
    }

    pub fn from_key(k: &str) -> Option<Out> {
        Out::ALL.into_iter().find(|o| o.key() == k)
    }

    /// The output asked for with BARFOO_OUTPUT, if any.
    pub fn from_env() -> Option<Out> {
        std::env::var("BARFOO_OUTPUT").ok().and_then(|v| Out::from_key(&v))
    }
}

pub enum Event {
    /// Queue index and a description of the output path.
    TrackStarted(usize, String),
    Position(f64),
    Paused(bool),
    Stopped,
    Error(String),
    /// Name of the output now in use.
    Output(String),
    /// The amp's volume (0-100) and whether it is muted, as it reports them.
    Volume(u32, bool),
    /// What the phone output's app should play now (None: nothing).
    Phone(Option<PhoneStream>),
}

pub struct Player {
    tx: Sender<Cmd>,
    pub events: Receiver<Event>,
    pub queue: Queue,
}

impl Player {
    pub fn new(device: String, buffer_ms: u32) -> Self {
        let (tx, rx) = channel();
        let (etx, events) = channel();
        let queue: Queue = Arc::new(Mutex::new(Vec::new()));
        let q = queue.clone();
        std::thread::Builder::new()
            .name("playback".into())
            .spawn(move || {
                let sink = crate::output::passthrough_codecs(&device);
                let mut e = Engine {
                    rx, etx, queue: q, hdmi: (device.clone(), sink.clone()), device, buffer_ms, cur: None, next: None, sink, out: None,
                    paused: false, toggled: None, dlna: false, link: None, renderer: None, remote: None, shuffle: false, order: Vec::new(),
                    pipewire: false, gain_mode: Gain::Off, gain: 1.0, gain_info: String::new(),
                    volume: None, volume_check: Instant::now(),
                    phone: false, phone_client: String::new(), phone_quality: Quality::High, phone_server: None, phone_now: None,
                    phone_gen: 0, last_pos: std::cell::Cell::new(0.0), gone: std::cell::Cell::new(false),
                };
                e.select(Out::from_env().unwrap_or(Out::PipeWire));
                e.run()
            })
            .expect("spawn playback thread");
        Player { tx, events, queue }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// Put `tracks` in the queue in place of what is there, while the track with playlist
    /// entry `playing` plays on (0: none does). The engine is told where that track is now or,
    /// when it was taken out, where the track after it is. Returns its new index, if it has one.
    pub fn requeue(&self, tracks: Vec<Arc<Track>>, playing: i64) -> Option<usize> {
        let mut q = self.queue.lock().unwrap();
        let place = placed(&q, &tracks, playing);
        *q = tracks;
        drop(q);
        match place {
            Some(Ok(i)) => {
                self.send(Cmd::Current(i));
                Some(i)
            }
            Some(Err(next)) => {
                self.send(Cmd::Gone(next));
                None
            }
            None => None,
        }
    }

    /// Silence the output straight away, waiting briefly for it to happen.
    pub fn quit(&self) {
        let (tx, rx) = channel();
        if self.tx.send(Cmd::Quit(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_millis(1500));
        }
    }
}

/// Where the track with playlist entry `playing` (0: none) is in `new`: `Ok` with its index or,
/// when it was taken out, `Err` with the index of the first track after it in `old` that is
/// still there (`new.len()` when none is). None when it wasn't in `old` either.
fn placed(old: &[Arc<Track>], new: &[Arc<Track>], playing: i64) -> Option<Result<usize, usize>> {
    if playing == 0 {
        return None;
    }
    if let Some(i) = new.iter().position(|t| t.id == playing) {
        return Some(Ok(i));
    }
    let at = old.iter().position(|t| t.id == playing)?;
    let index: std::collections::HashMap<i64, usize> = new.iter().enumerate().map(|(i, t)| (t.id, i)).collect();
    Some(Err(old[at + 1..].iter().find_map(|t| index.get(&t.id).copied()).unwrap_or(new.len())))
}

/// Whether both are the same piece of the same file.
fn same_audio(a: &Track, b: &Track) -> bool {
    a.path == b.path && a.subtrack == b.subtrack && a.start == b.start && a.end == b.end
}

struct Engine {
    rx: Receiver<Cmd>,
    etx: Sender<Event>,
    queue: Queue,
    /// The output device in use: the HDMI device, or the System output's.
    device: String,
    /// The HDMI device and the bitstreams it accepts, kept while another output is chosen.
    hdmi: (String, Vec<String>),
    buffer_ms: u32,
    cur: Option<(usize, Ahead)>,
    /// The track that comes next, opened while the end of the current one is still to be heard: opening
    /// one can take longer than the device's buffer lasts.
    next: Option<(Arc<Track>, Opening)>,
    /// Compressed formats the sink accepts as a bitstream.
    sink: Vec<String>,
    out: Option<DeviceOut>,
    paused: bool,
    /// When pause was last changed here and the phone hasn't said yet that it followed.
    toggled: Option<Instant>,
    /// DLNA output selected; `link` is the renderer and the media server once found.
    dlna: bool,
    link: Option<(Renderer, Arc<Server>)>,
    /// The renderer chosen.
    renderer: Option<crate::dlna::Device>,
    remote: Option<Remote>,
    shuffle: bool,
    /// Random playing order (queue indices) while shuffle is on; rebuilt when stale.
    order: Vec<usize>,
    /// The System (PipeWire) output is chosen: the only one ReplayGain applies to.
    pipewire: bool,
    gain_mode: Gain,
    /// Linear factor for the current track (1.0: untouched), and how it was chosen.
    gain: f64,
    gain_info: String,
    /// The amp's volume and mute as last read, and when to read them again.
    volume: Option<(u32, bool)>,
    volume_check: Instant,
    /// Phone output selected: the companion app `phone_client` plays what `phone_now` holds.
    phone: bool,
    phone_client: String,
    phone_quality: Quality,
    /// The media server, once the phone output has played.
    phone_server: Option<Arc<Server>>,
    phone_now: Option<OnPhone>,
    phone_gen: u64,
    /// The last position reported, whatever the output.
    last_pos: std::cell::Cell<f64>,
    /// The playing track was taken out of the queue (`Cmd::Gone`): the current index is then
    /// the track that took its place, which plays next. Over once a track starts.
    gone: std::cell::Cell<bool>,
}

/// The track the phone is playing.
struct OnPhone {
    idx: usize,
    track: Arc<Track>,
    stream: PhoneStream,
    /// When the stream was handed over, and when the phone last reported on it.
    since: Instant,
    heard: Option<Instant>,
    /// Last position reported, seconds into the track.
    position: f64,
}

/// How long the phone may stay silent before the output gives up: first to start a stream,
/// then between reports.
const PHONE_START: Duration = Duration::from_secs(30);
const PHONE_SILENCE: Duration = Duration::from_secs(20);
/// How long the phone may take to follow a pause or resume made here: it asks for the state every
/// two seconds with its screen off.
const PHONE_FOLLOWS: Duration = Duration::from_secs(4);

/// What the renderer is playing on our behalf.
struct Remote {
    idx: usize,
    /// Track queued as the gapless follow-on: queue index, URL path and its span.
    next: Option<(usize, String, Span)>,
    /// When the renderer plays several SACD tracks as one stream, those tracks in stream
    /// order. Empty for a stream of one track.
    span: Span,
    /// Which of `span` is playing.
    part: usize,
    started: Instant,
    seen_playing: bool,
    /// Polls in a row the renderer didn't answer, and when it last did.
    failures: u32,
    answered: Instant,
}

/// One track of a stream of several.
#[derive(Clone)]
struct Part {
    /// Its queue index; None once it was taken out of the queue.
    idx: Option<usize>,
    /// Its playlist entry, to find it again when the queue changes.
    id: i64,
    /// Where it starts in the stream, seconds.
    at: f64,
}

type Span = Vec<Part>;

/// What a stream handed to the phone is.
#[derive(Clone, Copy, PartialEq)]
enum Load {
    /// A track starting.
    New,
    /// The playing track from another place.
    Seek,
    /// The playing track again, for another phone or at another quality.
    Again,
}

/// How long a renderer may go without answering before contact counts as lost.
const LOST: Duration = Duration::from_secs(10);

/// Put the items in a random order (xorshift; the seed can't be 0).
pub fn shuffle<T>(items: &mut [T], seed: &mut u64) {
    for i in (1..items.len()).rev() {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        items.swap(i, (*seed % (i as u64 + 1)) as usize);
    }
}

impl Engine {
    /// Make `order` a random permutation of the queue that starts with `current`.
    fn sync_order(&mut self, current: usize) {
        let len = self.queue.lock().unwrap().len();
        if self.order.len() == len && self.order.contains(&current) {
            return;
        }
        let mut rest: Vec<usize> = (0..len).filter(|i| *i != current).collect();
        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            | 1;
        shuffle(&mut rest, &mut seed);
        self.order = std::iter::once(current).filter(|c| *c < len).chain(rest).collect();
    }

    /// Queue index to play after the current track, at `idx` (an index past the end means
    /// "nothing left"). One taken out of the queue is followed by the track at `idx` itself.
    fn following(&mut self, idx: usize) -> usize {
        if self.gone.get() {
            return idx;
        }
        self.after(idx)
    }

    /// Queue index to play after the track at `idx`.
    fn after(&mut self, idx: usize) -> usize {
        if !self.shuffle {
            return idx + 1;
        }
        self.sync_order(idx);
        let at = self.order.iter().position(|i| *i == idx);
        at.and_then(|p| self.order.get(p + 1).copied()).unwrap_or(usize::MAX)
    }

    fn preceding(&mut self, idx: usize) -> usize {
        if !self.shuffle {
            return idx.saturating_sub(1);
        }
        self.sync_order(idx);
        match self.order.iter().position(|i| *i == idx) {
            Some(p) if p > 0 => self.order[p - 1],
            _ => idx,
        }
    }

    fn url(&self, path: &str) -> String {
        let (r, s) = self.link.as_ref().unwrap();
        format!("http://{}:{}{}", r.local_ip, s.port, path)
    }

    /// Queue positions from `idx` on that are the same SACD image's following tracks in disc
    /// order (playing in queue order, not shuffled): what can go to the renderer as one stream.
    fn sacd_run(&self, idx: usize) -> Vec<usize> {
        let queue = self.queue.lock().unwrap();
        let mut run = vec![idx];
        let Some(first) = queue.get(idx) else { return run };
        if self.shuffle || first.subtrack == 0 || !first.path.to_lowercase().ends_with(".iso") {
            return run;
        }
        while let (Some(prev), Some(next)) = (queue.get(*run.last().unwrap()), queue.get(run.last().unwrap() + 1)) {
            if next.path != first.path || next.subtrack != prev.subtrack + 1 {
                break;
            }
            run.push(run.last().unwrap() + 1);
        }
        run
    }

    /// Hand track `idx` to the renderer, as the current track or as the queued next one. SACD
    /// tracks sent as native DSD go with the tracks after them on the disc as one stream: the
    /// renderer leaves a gap between DSD files.
    fn remote_load(&self, idx: usize, next: bool) -> Result<Option<(String, String, Span)>, String> {
        let Some(track) = self.queue.lock().unwrap().get(idx).cloned() else { return Ok(None) };
        let run = self.sacd_run(idx);
        let tracks: Vec<Arc<Track>> = {
            let q = self.queue.lock().unwrap();
            run.iter().filter_map(|i| q.get(*i).cloned()).collect()
        };
        let (r, s) = self.link.as_ref().unwrap();
        let last = tracks.last().map(|t| t.subtrack).unwrap_or(track.subtrack);
        let p = s.publish_span(&track, last);
        let span: Span = if p.spans {
            match crate::dsdpad::span_offsets(&track.path, track.subtrack, last) {
                Ok(o) if o.len() == run.len() && tracks.len() == run.len() => {
                    run.iter().zip(&tracks).zip(o).map(|((i, t), (_, at))| Part { idx: Some(*i), id: t.id, at }).collect()
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let duration = match (span.last(), tracks.last()) {
            (Some(part), Some(t)) => part.at + t.duration,
            _ => track.duration,
        };
        r.set_uri(next, &self.url(&p.path), p.mime, p.features, &track.display_title(), &track.artist, &track.album, duration)
            .map_err(|e| format!("{e:#}"))?;
        let how = if span.len() > 1 { format!("{} | tracks {}–{} as one stream", p.how, track.subtrack, last) } else { p.how };
        Ok(Some((p.path, format!("{} | {} → DLNA {}", track.codec.to_uppercase(), how, r.label()), span)))
    }

    /// Find the renderer, and the media server it fetches from, unless they are known.
    fn ensure_link(&mut self) -> bool {
        if self.link.is_none() {
            let found = match &self.renderer {
                Some(d) => crate::dlna::find(d),
                None => crate::dlna::discover(&crate::config::dlna_renderer()),
            };
            let found = found.and_then(|r| Ok((r, crate::httpd::shared()?)));
            match found {
                Ok((r, s)) => {
                    s.set_device(&r.id);
                    self.link = Some((r, s));
                }
                Err(e) => {
                    self.emit(Event::Error(format!("{e:#}")));
                    return false;
                }
            }
        }
        true
    }

    /// Forget the renderer, so that the next track looks for it again: it may come back at
    /// another address.
    fn drop_link(&mut self) {
        self.link = None;
        self.volume = None;
    }

    /// Read the amp's volume and mute, telling the window when they changed (also when they
    /// were changed on the amp or by another app). A renderer that doesn't answer is asked
    /// again only after a while, as each try holds up the playback thread.
    fn poll_volume(&mut self, force: bool) {
        self.volume_check = Instant::now() + Duration::from_secs(30);
        let Some((r, _)) = self.link.as_ref() else { return };
        let Ok(v) = r.volume() else { return };
        let Ok(m) = r.muted() else { return };
        self.volume_check = Instant::now() + Duration::from_secs(2);
        if force || self.volume != Some((v, m)) {
            self.volume = Some((v, m));
            self.emit(Event::Volume(v, m));
        }
    }

    fn remote_start(&mut self, idx: usize) {
        self.gone.set(false);
        if crate::formattest::running() {
            self.emit(Event::Error("a format test is using the renderer: stop it first".into()));
            return self.emit(Event::Stopped);
        }
        if !self.ensure_link() {
            return self.emit(Event::Stopped);
        }
        let loaded = self.remote_load(idx, false).and_then(|l| match l {
            Some(l) => self.link.as_ref().unwrap().0.play().map(|_| Some(l)).map_err(|e| format!("{e:#}")),
            None => Ok(None),
        });
        match loaded {
            Ok(Some((_, info, span))) => {
                self.paused = false;
                let now = Instant::now();
                self.remote = Some(Remote { idx, next: None, span, part: 0, started: now, seen_playing: false, failures: 0, answered: now });
                self.emit(Event::TrackStarted(idx, info));
                self.remote_queue_next();
            }
            Ok(None) => self.remote_stop(),
            Err(e) => {
                self.emit(Event::Error(e));
                // No answer at all: it may be back later at another address, so it is looked for
                // again next time. One that answered and refused stays known.
                if self.link.as_ref().is_some_and(|(r, _)| r.state().is_err()) {
                    self.drop_link();
                }
                self.remote_stop();
            }
        }
    }

    /// Queue the following track on the renderer so it can join without a gap.
    fn remote_queue_next(&mut self) {
        let Some(r) = self.remote.as_ref() else { return };
        // After the stream now playing: after its last track still in the queue, or, when the
        // playing track is its last, after that one.
        let later = r.span.iter().skip(r.part + 1).rev().find_map(|p| p.idx);
        let cur = r.idx;
        let idx = match later {
            Some(last) => self.after(last),
            None => self.following(cur),
        };
        let next = self.remote_load(idx, true).ok().flatten().map(|(path, _, span)| (idx, path, span));
        if let Some(r) = self.remote.as_mut() {
            r.next = next;
        }
    }

    fn remote_stop(&mut self) {
        if let (Some(_), Some((r, _))) = (self.remote.take(), self.link.as_ref()) {
            let _ = r.stop();
        }
        self.paused = false;
        self.emit(Event::Stopped);
    }

    /// Follow the renderer: position, pause state, gapless hand-over and end of track.
    fn remote_poll(&mut self) {
        let (Some(rem), Some((r, _))) = (self.remote.as_mut(), self.link.as_ref()) else { return };
        // One question after the other: a renderer that has gone quiet costs one timeout a poll.
        let answer = r.state().and_then(|s| Ok((s, r.position()?)));
        let Ok((state, pos)) = answer else {
            rem.failures += 1;
            // Silent for a while, over a few polls (one lost packet isn't enough): gone.
            if rem.failures >= 3 && rem.answered.elapsed() > LOST {
                self.remote = None;
                self.drop_link();
                self.emit(Event::Error("lost contact with the DLNA renderer".into()));
                self.emit(Event::Stopped);
            }
            return;
        };
        rem.failures = 0;
        rem.answered = Instant::now();
        if let Some((idx, path, span)) = rem.next.clone() {
            if pos.uri.contains(&path) {
                // The renderer moved on to the queued track by itself.
                rem.idx = idx;
                rem.next = None;
                rem.span = span;
                rem.part = 0;
                rem.started = Instant::now();
                let info = self.queue.lock().unwrap().get(idx).map(|t| t.codec.to_uppercase()).unwrap_or_default();
                let name = r.label();
                self.emit(Event::TrackStarted(idx, format!("{info} | gapless → DLNA {name}")));
                return self.remote_queue_next();
            }
        }
        match state.as_str() {
            "PLAYING" => {
                rem.seen_playing = true;
                // In a stream of several tracks: which one is playing, and how far into it. One
                // taken out of the queue meanwhile plays on unannounced.
                let mut secs = pos.secs;
                let mut moved = None;
                if let Some(k) = rem.span.iter().rposition(|p| p.at <= pos.secs + 0.25) {
                    secs = (pos.secs - rem.span[k].at).max(0.0);
                    if k != rem.part {
                        rem.part = k;
                        rem.started = Instant::now();
                        if let Some(i) = rem.span[k].idx {
                            rem.idx = i;
                            moved = Some(i);
                        }
                    }
                }
                if self.paused {
                    self.paused = false;
                    self.emit(Event::Paused(false));
                }
                if let Some(i) = moved {
                    let codec = self.queue.lock().unwrap().get(i).map(|t| t.codec.to_uppercase()).unwrap_or_default();
                    self.emit(Event::TrackStarted(i, format!("{codec} | native DSD, one stream (no gap) → DLNA {}", r.label())));
                }
                self.emit(Event::Position(secs));
            }
            "PAUSED_PLAYBACK" => {
                if !self.paused {
                    self.paused = true;
                    self.emit(Event::Paused(true));
                }
            }
            "STOPPED" | "NO_MEDIA_PRESENT" => {
                // Ended without taking the queued track (or there was none): move on ourselves.
                if rem.seen_playing || rem.started.elapsed() > Duration::from_secs(15) {
                    let (cur, ended) = (rem.idx, rem.seen_playing);
                    self.remote = None;
                    let next = self.following(cur);
                    if ended && self.queue.lock().unwrap().len() > next {
                        self.remote_start(next);
                    } else {
                        if !ended {
                            self.emit(Event::Error("the DLNA renderer did not start playing this track".into()));
                        }
                        self.emit(Event::Stopped);
                    }
                }
            }
            _ => {}
        }
    }

    fn remote_handle(&mut self, cmd: Cmd) {
        let r = self.link.as_ref().map(|l| &l.0);
        match cmd {
            Cmd::Play(i) => {
                self.order.clear();
                self.remote_start(i)
            }
            Cmd::Stop => self.remote_stop(),
            Cmd::Next => {
                if let Some(i) = self.remote.as_ref().map(|r| r.idx) {
                    let i = self.following(i);
                    self.remote_start(i);
                }
            }
            Cmd::Prev => {
                if let Some(i) = self.remote.as_ref().map(|r| r.idx) {
                    let i = self.preceding(i);
                    self.remote_start(i);
                }
            }
            Cmd::TogglePause => {
                if let (Some(_), Some(r)) = (&self.remote, r) {
                    let res = if self.paused { r.play() } else { r.pause() };
                    match res {
                        Ok(()) => {
                            self.paused = !self.paused;
                            self.emit(Event::Paused(self.paused));
                        }
                        Err(e) => self.emit(Event::Error(format!("{e:#}"))),
                    }
                }
            }
            Cmd::Seek(secs) => {
                if let (Some(rem), Some(r)) = (&self.remote, r) {
                    // Within a stream of several tracks, from where this track starts in it.
                    let at = rem.span.get(rem.part).map(|p| p.at).unwrap_or(0.0);
                    match r.seek(at + secs) {
                        Ok(()) => self.emit(Event::Position(secs)),
                        Err(e) => self.emit(Event::Error(format!("{e:#}"))),
                    }
                }
            }
            Cmd::Output(_) | Cmd::Renderer(_) | Cmd::Shuffle(_) | Cmd::ReplayGain(_) | Cmd::Quit(_) | Cmd::Volume(_) | Cmd::Mute(_) | Cmd::Current(_)
            | Cmd::Gone(_) | Cmd::PhoneTarget { .. } | Cmd::PhoneReport { .. } => {}
        }
    }

    /// Hand track `idx` to the phone, starting `at` seconds in.
    fn phone_start(&mut self, idx: usize, at: f64) {
        self.gone.set(false);
        let Some(track) = self.queue.lock().unwrap().get(idx).cloned() else { return self.phone_stop() };
        self.phone_load(idx, track, at, Load::New)
    }

    /// Hand `track`, at queue index `idx`, to the phone, starting `at` seconds in.
    fn phone_load(&mut self, idx: usize, track: Arc<Track>, at: f64, how: Load) {
        if self.phone_client.is_empty() {
            self.emit(Event::Error("no phone has chosen this output: choose it in the barfoo app".into()));
            return self.phone_stop();
        }
        if self.phone_server.is_none() {
            match crate::httpd::shared() {
                Ok(s) => self.phone_server = Some(s),
                Err(e) => {
                    self.emit(Event::Error(format!("can't serve the phone: {e:#}")));
                    return self.phone_stop();
                }
            }
        }
        let server = self.phone_server.as_ref().unwrap();
        let at = at.clamp(0.0, (track.duration - 0.5).max(0.0));
        let item = server.publish_phone(&track, self.phone_quality, at);
        self.phone_gen += 1;
        let stream = PhoneStream {
            client: self.phone_client.clone(), gen: self.phone_gen, port: server.port, path: item.path, start: at, seekable: item.seekable,
            quality: self.phone_quality,
        };
        // Starting a track plays it; the same one again (new quality) stays paused.
        let paused = self.paused && how != Load::New;
        self.phone_now = Some(OnPhone { idx, track: track.clone(), stream: stream.clone(), since: Instant::now(), heard: None, position: at });
        self.emit(Event::Phone(Some(stream)));
        // The status line names the stream, by the track's place in the queue: one taken out of
        // the queue has none.
        if how == Load::New || (how == Load::Again && !self.gone.get()) {
            let q = match self.phone_quality {
                Quality::Low => "low quality",
                Quality::High => "high quality",
            };
            self.emit(Event::TrackStarted(idx, format!("{} → {} → phone, {q}", track.codec.to_uppercase(), item.how)));
            self.paused = paused;
            if paused {
                self.emit(Event::Paused(true));
            }
        }
        if at > 0.0 {
            self.emit(Event::Position(at));
        }
    }

    fn phone_stop(&mut self) {
        if self.phone_now.take().is_some() {
            self.emit(Event::Phone(None));
        }
        self.paused = false;
        self.emit(Event::Stopped);
    }

    fn phone_report(&mut self, client: &str, gen: u64, position: f64, state: PhoneState) {
        let Some(n) = self.phone_now.as_mut() else { return };
        if client != self.phone_client || gen != n.stream.gen {
            return;
        }
        n.heard = Some(Instant::now());
        let idx = n.idx;
        match state {
            PhoneState::Playing | PhoneState::Paused => {
                if let Some(n) = self.phone_now.as_mut() {
                    n.position = position.max(0.0);
                }
                let paused = state == PhoneState::Paused;
                self.emit(Event::Position(position.max(0.0)));
                // Paused or resumed on the phone itself (headphones pulled out, say). A report
                // sent before the phone heard of a change made here doesn't undo that.
                if paused == self.paused {
                    self.toggled = None;
                } else if self.toggled.is_none_or(|t| t.elapsed() > PHONE_FOLLOWS) {
                    self.toggled = None;
                    self.paused = paused;
                    self.emit(Event::Paused(paused));
                }
            }
            PhoneState::Loading => {}
            PhoneState::Ended => {
                let next = self.following(idx);
                self.phone_start(next, 0.0);
            }
            PhoneState::Failed => {
                self.emit(Event::Error("the phone could not play this track".into()));
                let next = self.following(idx);
                self.phone_start(next, 0.0);
            }
        }
    }

    /// Give up on a phone that has stopped answering.
    fn phone_poll(&mut self) {
        let Some(n) = self.phone_now.as_ref() else { return };
        let silent = match n.heard {
            Some(t) => t.elapsed() > PHONE_SILENCE,
            None => n.since.elapsed() > PHONE_START,
        };
        if silent {
            self.emit(Event::Error("the phone stopped answering: is the barfoo app still running?".into()));
            self.phone_stop();
        }
    }

    fn phone_handle(&mut self, cmd: Cmd) {
        let at = self.phone_now.as_ref().map(|n| n.idx);
        match cmd {
            Cmd::Play(i) => {
                self.order.clear();
                self.phone_now = None;
                self.phone_start(i, 0.0)
            }
            Cmd::Stop => self.phone_stop(),
            Cmd::Next => {
                if let Some(i) = at {
                    let i = self.following(i);
                    self.phone_start(i, 0.0);
                }
            }
            Cmd::Prev => {
                if let Some(i) = at {
                    let i = self.preceding(i);
                    self.phone_start(i, 0.0);
                }
            }
            // The phone follows `paused` in the state it reads.
            Cmd::TogglePause => {
                if at.is_some() {
                    self.paused = !self.paused;
                    self.toggled = Some(Instant::now());
                    self.emit(Event::Paused(self.paused));
                }
            }
            Cmd::Seek(secs) => {
                if let Some((i, track)) = self.phone_now.as_ref().map(|n| (n.idx, n.track.clone())) {
                    self.phone_load(i, track, secs, Load::Seek);
                }
            }
            _ => {}
        }
    }

    fn select(&mut self, o: Out) {
        // Let go of the device so the next track opens the new one.
        self.out = None;
        self.dlna = o == Out::Dlna;
        self.pipewire = o == Out::PipeWire;
        self.phone = o == Out::Phone;
        if self.dlna && self.ensure_link() {
            // Show the amp's volume as soon as it is the output.
            self.poll_volume(true);
        }
        match o {
            Out::PipeWire => {
                self.device = crate::config::PIPEWIRE_DEVICE.to_string();
                // PipeWire takes PCM only: compressed formats are decoded.
                self.sink = Vec::new();
            }
            _ => (self.device, self.sink) = self.hdmi.clone(),
        }
    }

    /// The format the device is opened with. PipeWire always gets 32-bit samples, so a
    /// gain can be applied (or changed mid-track) without losing precision or reopening.
    fn device_fmt(&self, f: &crate::decode::PcmFormat) -> crate::decode::PcmFormat {
        let mut f = f.clone();
        if self.pipewire && f.spdif.is_none() {
            f.bits = 32;
        }
        f
    }

    /// The ReplayGain factor for a track: its track or album gain, lowered if needed so the
    /// peak doesn't clip. Tracks without ReplayGain tags play as they are.
    fn replaygain(&self, t: &Track) -> (f64, String) {
        let disc = crate::metabase::handles(t);
        if !self.pipewire || self.gain_mode == Gain::Off || (t.subtrack != 0 && !disc) || t.path.to_lowercase().ends_with(".cue") {
            return (1.0, String::new());
        }
        let Ok(tags) = crate::tags::read_t(t) else { return (1.0, String::new()) };
        let album = match self.gain_mode {
            Gain::Album => true,
            Gain::Auto => !self.shuffle,
            _ => false,
        };
        crate::rg::factor(&tags, album, true).unwrap_or_else(|| (1.0, "no ReplayGain info".into()))
    }

    fn emit(&self, e: Event) {
        match e {
            Event::Position(p) => self.last_pos.set(p),
            Event::TrackStarted(..) | Event::Stopped => {
                self.last_pos.set(0.0);
                self.gone.set(false);
            }
            _ => {}
        }
        let _ = self.etx.send(e);
    }

    fn stop(&mut self, discard: bool) {
        self.cur = None;
        self.next = None;
        self.paused = false;
        if let Some(mut o) = self.out.take() {
            if discard {
                o.flush();
            } else {
                o.drain();
            }
        }
        self.emit(Event::Stopped);
    }

    /// Start the track at `idx`. `discard` drops queued audio (user action) instead of
    /// letting it play out (natural track transition).
    fn start(&mut self, mut idx: usize, discard: bool) {
        self.gone.set(false);
        // Its decoding would slow down the next one's.
        self.cur = None;
        // Android tells what is connected now, which may have changed.
        if cfg!(target_os = "android") && !self.pipewire {
            self.sink = crate::output::passthrough_codecs(&self.device);
        }
        loop {
            let track = self.queue.lock().unwrap().get(idx).cloned();
            let Some(track) = track else { return self.stop(discard) };
            let opening = match self.next.take() {
                Some((t, opening)) if same_audio(&t, &track) => Ok(opening),
                _ => Ahead::begin(&track, &self.sink),
            };
            let dec = match opening.and_then(Opening::finish) {
                Ok(d) => d,
                Err(e) => {
                    self.emit(Event::Error(format!("{e:#}")));
                    idx = self.following(idx);
                    continue;
                }
            };
            let want = self.device_fmt(dec.fmt());
            let reuse = self.out.as_ref().is_some_and(|o| o.fmt == want);
            if reuse {
                if discard {
                    self.out.as_mut().unwrap().flush();
                }
            } else {
                if let Some(mut o) = self.out.take() {
                    if discard {
                        o.flush();
                    } else {
                        o.drain();
                    }
                }
                match DeviceOut::open(&self.device, &want, self.buffer_ms) {
                    Ok(o) => self.out = Some(o),
                    // What Android says of a device isn't always so: then the track is decoded.
                    Err(_) if cfg!(target_os = "android") && want.spdif.is_some() => {
                        self.sink.clear();
                        continue;
                    }
                    Err(e) => {
                        self.emit(Event::Error(format!("{e:#}")));
                        return self.stop(true);
                    }
                }
            }
            let o = self.out.as_ref().unwrap();
            let device = if cfg!(target_os = "android") && self.pipewire { "Android" } else { &self.device };
            let info = if dec.fmt().spdif.is_some() {
                format!("{} bitstream (untouched) → {} {:?}", dec.codec().to_uppercase(), device, o.sample_format)
            } else {
                format!(
                    "{} | {} Hz | {} bit | {} ch → {} {:?}",
                    dec.codec().to_uppercase(),
                    dec.fmt().rate,
                    dec.fmt().bits,
                    dec.fmt().channels,
                    device,
                    o.sample_format
                )
            };
            (self.gain, self.gain_info) = self.replaygain(&track);
            let info = if self.gain_info.is_empty() { info } else { format!("{info} | ReplayGain: {}", self.gain_info) };
            self.cur = Some((idx, dec));
            self.paused = false;
            self.emit(Event::TrackStarted(idx, info));
            return;
        }
    }

    /// Opens the track after the current one, once that is decoded to its end.
    fn prepare_next(&mut self) {
        let Some((idx, dec)) = self.cur.as_ref() else { return };
        if self.next.is_some() || !dec.ended() {
            return;
        }
        let idx = self.following(*idx);
        let track = self.queue.lock().unwrap().get(idx).cloned();
        self.next = track.and_then(|t| Some((t.clone(), Ahead::begin(&t, &self.sink).ok()?)));
    }

    fn handle(&mut self, cmd: Cmd) {
        if let Cmd::PhoneTarget { client, quality } = cmd {
            let changed = client != self.phone_client || quality != self.phone_quality;
            (self.phone_client, self.phone_quality) = (client, quality);
            if changed {
                // Carry on from the same place, for the new phone or at the new quality.
                if let Some((i, track, at)) = self.phone_now.as_ref().map(|n| (n.idx, n.track.clone(), n.position)) {
                    self.phone_load(i, track, at, Load::Again);
                }
            }
            return;
        }
        if let Cmd::PhoneReport { client, gen, position, state } = cmd {
            return self.phone_report(&client, gen, position, state);
        }
        if let Cmd::Current(i) | Cmd::Gone(i) = cmd {
            // Another track may come next now.
            self.next = None;
            let playing = self.cur.is_some() || self.remote.is_some() || self.phone_now.is_some();
            self.gone.set(playing && matches!(cmd, Cmd::Gone(_)));
            if let Some(n) = self.phone_now.as_mut() {
                n.idx = i;
            }
            if let Some(cur) = self.cur.as_mut() {
                cur.0 = i;
            }
            self.order.clear();
            if let Some(r) = self.remote.as_mut() {
                r.idx = i;
                // Where the tracks of the stream playing are now.
                let q = self.queue.lock().unwrap();
                for p in r.span.iter_mut() {
                    p.idx = q.iter().position(|t| t.id == p.id);
                }
                drop(q);
                // The follow-on the renderer holds may no longer be the next row.
                self.remote_queue_next();
            }
            return;
        }
        if let Cmd::Volume(_) | Cmd::Mute(_) = cmd {
            if self.dlna && self.ensure_link() {
                let r = &self.link.as_ref().unwrap().0;
                let done = match cmd {
                    Cmd::Volume(v) => r.set_volume(v),
                    Cmd::Mute(m) => r.set_mute(m),
                    _ => Ok(()),
                };
                if let Err(e) = done {
                    self.emit(Event::Error(format!("{e:#}")));
                }
                self.poll_volume(true);
            }
            return;
        }
        if let Cmd::Quit(done) = cmd {
            if self.phone_now.is_some() {
                self.phone_stop();
            } else if self.remote.is_some() {
                self.remote_stop();
            } else {
                // Drop what is queued in the device rather than letting it play out.
                self.stop(true);
            }
            self.out = None;
            let _ = done.send(());
            return;
        }
        if let Cmd::Renderer(d) = cmd {
            if self.renderer.as_ref().is_none_or(|r| r.id != d.id) {
                if self.remote.is_some() {
                    self.remote_stop();
                }
                self.drop_link();
            }
            self.renderer = Some(d);
            return;
        }
        if let Cmd::Output(o) = cmd {
            // Switching to the phone mid-track carries on there from the same place (unless the
            // track was taken out of the queue, which leaves it no place in the queue to name).
            let playing = self.cur.as_ref().map(|c| c.0).or(self.remote.as_ref().map(|r| r.idx)).or(self.phone_now.as_ref().map(|n| n.idx));
            let resume = playing.filter(|_| o == Out::Phone && !self.phone && !self.gone.get()).map(|i| (i, self.last_pos.get()));
            if self.phone_now.is_some() {
                self.phone_stop();
            } else if self.remote.is_some() {
                self.remote_stop();
            } else if self.cur.is_some() {
                self.stop(true);
            }
            self.select(o);
            let name = match o {
                Out::Dlna => match self.renderer.as_ref().map_or_else(crate::config::dlna_renderer, |d| d.label()) {
                    r if r.is_empty() => "DLNA".to_string(),
                    r => format!("DLNA {r}"),
                },
                Out::PipeWire if cfg!(windows) => "Windows (system output)".to_string(),
                Out::PipeWire if cfg!(target_os = "android") => "Android (system output)".to_string(),
                Out::PipeWire => "PipeWire (system output)".to_string(),
                Out::Hdmi if cfg!(windows) => format!("{} (exclusive)", self.device),
                Out::Hdmi if cfg!(target_os = "android") => self.device.clone(),
                Out::Hdmi => format!("HDMI {}", self.device),
                Out::Phone => "the phone running the barfoo app".to_string(),
            };
            self.emit(Event::Output(name));
            if let Some((i, at)) = resume {
                self.phone_start(i, at);
            }
            return;
        }
        if let Cmd::ReplayGain(g) = cmd {
            self.gain_mode = g;
            // A track taken out of the queue keeps its gain: its index is another track's.
            let track = self.cur.as_ref().filter(|_| !self.gone.get()).and_then(|(i, _)| self.queue.lock().unwrap().get(*i).cloned());
            if let Some(t) = track {
                (self.gain, self.gain_info) = self.replaygain(&t);
            }
            return;
        }
        if let Cmd::Shuffle(on) = cmd {
            self.shuffle = on;
            self.order.clear();
            self.next = None;
            if self.remote.is_some() {
                // The renderer already holds the old "next" track; queue the new choice.
                self.remote_queue_next();
            }
            return;
        }
        if self.dlna {
            return self.remote_handle(cmd);
        }
        if self.phone {
            return self.phone_handle(cmd);
        }
        match cmd {
            Cmd::Output(_) | Cmd::Renderer(_) | Cmd::Shuffle(_) | Cmd::ReplayGain(_) | Cmd::Quit(_) | Cmd::Volume(_) | Cmd::Mute(_) | Cmd::Current(_)
            | Cmd::Gone(_) | Cmd::PhoneTarget { .. } | Cmd::PhoneReport { .. } => {}
            Cmd::Play(i) => {
                self.order.clear();
                self.start(i, true)
            }
            Cmd::Stop => self.stop(true),
            Cmd::Next => {
                if let Some(i) = self.cur.as_ref().map(|c| c.0) {
                    let i = self.following(i);
                    self.start(i, true);
                }
            }
            Cmd::Prev => {
                if let Some(i) = self.cur.as_ref().map(|c| c.0) {
                    let i = self.preceding(i);
                    self.start(i, true);
                }
            }
            Cmd::TogglePause => {
                if let (Some(_), Some(o)) = (&self.cur, self.out.as_mut()) {
                    self.paused = !self.paused;
                    o.pause(self.paused);
                    self.emit(Event::Paused(self.paused));
                }
            }
            Cmd::Seek(secs) => {
                if let Some((_, dec)) = self.cur.as_mut() {
                    match dec.seek(secs) {
                        Ok(()) => {
                            if let Some(o) = self.out.as_mut() {
                                o.flush();
                            }
                            self.emit(Event::Position(secs));
                        }
                        Err(e) => self.emit(Event::Error(format!("seek: {e:#}"))),
                    }
                }
            }
        }
    }

    fn run(mut self) {
        loop {
            if self.phone {
                match self.rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(cmd) => self.handle(cmd),
                    Err(RecvTimeoutError::Timeout) => self.phone_poll(),
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                continue;
            }
            if self.dlna {
                match self.rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(cmd) => self.handle(cmd),
                    Err(RecvTimeoutError::Timeout) => {
                        self.remote_poll();
                        if Instant::now() >= self.volume_check {
                            self.poll_volume(false);
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        if let (Some(_), Some((r, _))) = (&self.remote, &self.link) {
                            let _ = r.stop();
                        }
                        return;
                    }
                }
                continue;
            }
            let active = self.cur.is_some() && !self.paused;
            let cmd = if active {
                match self.rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => return,
                }
            } else {
                match self.rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => return,
                }
            };
            if let Some(cmd) = cmd {
                self.handle(cmd);
                continue;
            }
            let (idx, dec) = self.cur.as_mut().unwrap();
            let idx = *idx;
            match dec.next() {
                Ok(Some(mut chunk)) => {
                    if self.gain != 1.0 {
                        let g = self.gain;
                        for v in chunk.data.iter_mut() {
                            *v = (*v as f64 * g).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
                        }
                    }
                    let out = self.out.as_mut().unwrap();
                    let frames = chunk.data.len() / out.fmt.channels as usize;
                    if let Err(e) = out.write(&chunk.data) {
                        self.emit(Event::Error(format!("output: {e:#}")));
                        self.stop(true);
                        continue;
                    }
                    let out = self.out.as_ref().unwrap();
                    let pos = chunk.pos + frames as f64 / out.fmt.rate as f64 - out.delay_secs();
                    self.emit(Event::Position(pos.max(0.0)));
                    self.prepare_next();
                }
                Ok(None) => {
                    let next = self.following(idx);
                    self.start(next, false)
                }
                Err(e) => {
                    self.emit(Event::Error(format!("decode: {e:#}")));
                    let next = self.following(idx);
                    self.start(next, false);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_the_playing_track_went() {
        let t = |id| Arc::new(Track { id, ..Default::default() });
        let old: Vec<_> = (1..=5).map(t).collect();
        // Rows above it removed: it moved up.
        assert_eq!(placed(&old, &[t(1), t(3), t(4), t(5)], 3), Some(Ok(1)));
        // A sort: found wherever it went.
        assert_eq!(placed(&old, &[t(5), t(4), t(3), t(2), t(1)], 3), Some(Ok(2)));
        // Taken out: the track after it is next, at its new place.
        assert_eq!(placed(&old, &[t(1), t(2), t(4), t(5)], 3), Some(Err(2)));
        assert_eq!(placed(&old, &[t(1), t(5)], 3), Some(Err(1)));
        // Taken out with everything after it: nothing is next.
        assert_eq!(placed(&old, &[t(1), t(2)], 3), Some(Err(2)));
        // Nothing playing, or playing from another list.
        assert_eq!(placed(&old, &old, 0), None);
        assert_eq!(placed(&old, &old[..2], 9), None);
    }
}
