//! Playback thread: feeds the output device with the queue, decoded ahead of it (see `ahead`), or hands
//! the tracks to a DLNA renderer or the companion app's phone to play. Consecutive tracks with the same PCM
//! format share one open device stream, which is what makes playback gapless.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::ahead::{Ahead, Opening, LOOK};
#[cfg(not(test))]
use crate::output::DeviceOut;
#[cfg(test)]
use tests::DeviceOut;
use crate::track::Track;
use crate::dlna::Renderer;
use crate::httpd::{PhoneItem, Quality, Server};
use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use std::sync::Arc;

/// The queue is the engine's own: each change comes as a command, in its turn, so that a place in it always means the same
/// to all of the engine. The window and the remote API know tracks by their ids.
pub type Queue = Vec<Arc<Track>>;

pub enum Cmd {
    /// Play this queue from this place on.
    Play(Queue, usize),
    TogglePause,
    /// Pause (true) or play on (false); nothing when it is so already.
    Pause(bool),
    Stop,
    /// To these seconds in the track with this id, which is the one shown when it was asked for (0: none was yet).
    Seek(i64, f64),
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
    /// Volume trims per channel on playback, in dB (channel id, dB), one or several at once. Local
    /// PCM output only: a bitstream can't be changed. 0 dB everywhere leaves the samples
    /// untouched (bit-perfect). Takes effect at once.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    ChannelGain(Vec<(i32, f64)>),
    /// Stop now, dropping buffered audio (and stopping the renderer), then answer.
    Quit(Sender<()>),
    /// The amp's own volume (0-100) and mute, over the network (DLNA output only).
    Volume(u32),
    Mute(bool),
    /// The queue as it is now, while the track playing plays on, also when it is no longer in it.
    Queue(Queue),
    /// More tracks at the end of the queue.
    Add(Queue),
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
    /// WASAPI exclusive mode on Windows, or a device taken over on macOS (without passthrough).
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
            Out::Hdmi if cfg!(any(windows, target_os = "macos")) => "Exclusive (bit-perfect)",
            Out::Hdmi => "HDMI (bit-perfect)",
            Out::PipeWire if cfg!(windows) => "System (Windows)",
            Out::PipeWire if cfg!(target_os = "macos") => "System (macOS)",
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

/// The error of an output that wants to be opened again, as it is to play through another device now.
#[derive(Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Moved;

impl std::fmt::Display for Moved {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the system plays through another device now")
    }
}

impl std::error::Error for Moved {}

pub enum Event {
    /// The track and a description of the output path.
    TrackStarted(Arc<Track>, String),
    Position(f64),
    Paused(bool),
    Stopped,
    Error(String),
    /// Name of the output now in use.
    Output(String),
    /// The channels of the track now playing, in stream order, with their trims in dB (empty:
    /// a bitstream, or an output that plays the file itself, where nothing can be trimmed).
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    Channels(Vec<(i32, f64)>),
    /// The amp's volume (0-100) and whether it is muted, as it reports them.
    Volume(u32, bool),
    /// What the phone output's app should play now (None: nothing).
    Phone(Option<PhoneStream>),
}

/// Scale interleaved samples (left-justified in i32) by `gain` and by each channel's own factor
/// (`factors`, in stream order; empty: none). One rounding, saturating at full scale. A sample
/// whose factor is exactly 1 is left alone, so unity stays bit-perfect.
fn scale(data: &mut [i32], gain: f64, factors: &[f64]) {
    // As `f64::round`, which is a call of a function: the largest number below a half more, away from zero, and the rest cut off.
    const HALF: f64 = 0.5 - f64::EPSILON / 4.0;
    let by = |v: &mut i32, f: f64| {
        let p = *v as f64 * f;
        *v = (p + HALF.copysign(p)) as i32;
    };
    if factors.iter().all(|f| *f == 1.0) {
        if gain != 1.0 {
            data.iter_mut().for_each(|v| by(v, gain));
        }
        return;
    }
    for frame in data.chunks_mut(factors.len()) {
        for (v, factor) in frame.iter_mut().zip(factors) {
            let f = gain * factor;
            if f != 1.0 {
                by(v, f);
            }
        }
    }
}

pub struct Player {
    tx: Sender<Cmd>,
    pub events: Receiver<Event>,
    /// The ids of the tracks in the queue last sent.
    ids: std::cell::RefCell<Vec<i64>>,
}

impl Player {
    pub fn new(device: String, buffer_ms: u32) -> Self {
        let (tx, rx) = channel();
        let (etx, events) = channel();
        std::thread::Builder::new()
            .name("playback".into())
            .spawn(move || {
                let sink = crate::output::passthrough_codecs(&device);
                let mut e = Engine::idle(rx, etx, Vec::new(), device, sink, buffer_ms);
                e.select(Out::from_env().unwrap_or(Out::PipeWire));
                e.run()
            })
            .expect("spawn playback thread");
        Player { tx, events, ids: Default::default() }
    }

    /// A second handle for sending commands (to the window's controls).
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn sender(&self) -> Sender<Cmd> {
        self.tx.clone()
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// Play `tracks` from the one at `at` on.
    pub fn play(&self, tracks: Queue, at: usize) {
        *self.ids.borrow_mut() = tracks.iter().map(|t| t.id).collect();
        self.send(Cmd::Play(tracks, at));
    }

    /// Put `tracks` in the queue in place of what is there, while what plays plays on.
    pub fn requeue(&self, tracks: Queue) {
        *self.ids.borrow_mut() = tracks.iter().map(|t| t.id).collect();
        self.send(Cmd::Queue(tracks));
    }

    /// Put `tracks` at the end of the queue.
    pub fn add(&self, tracks: Queue) {
        self.ids.borrow_mut().extend(tracks.iter().map(|t| t.id));
        self.send(Cmd::Add(tracks));
    }

    /// Where the track with this id is in the queue last sent.
    pub fn row(&self, id: i64) -> Option<usize> {
        self.ids.borrow().iter().position(|i| *i == id)
    }

    /// Silence the output straight away, waiting briefly for it to happen.
    pub fn quit(&self) {
        let (tx, rx) = channel();
        if self.tx.send(Cmd::Quit(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_millis(1500));
        }
    }
}

/// Where the track at `at` in `old` is in `new`, and false; true when it isn't there or (`gone`) was taken out before, and `at` is the
/// place of what comes after it: then where the first track from there on is that is still there (`new.len()` when none is).
fn placed(old: &[Arc<Track>], new: &[Arc<Track>], at: usize, gone: bool) -> (usize, bool) {
    let mut from = at;
    if !gone {
        if let Some(i) = old.get(at).and_then(|own| new.iter().position(|t| t.id == own.id)) {
            return (i, false);
        }
        from += 1;
    }
    let index: std::collections::HashMap<i64, usize> = new.iter().enumerate().map(|(i, t)| (t.id, i)).collect();
    (old.iter().skip(from).find_map(|t| index.get(&t.id).copied()).unwrap_or(new.len()), true)
}

/// The ReplayGain factor for a track with these tags: its track or album gain, lowered if needed so the
/// peak doesn't clip. Tracks without ReplayGain tags play as they are.
fn replaygain(tags: &crate::titlefmt::Fields, mode: Gain, shuffle: bool) -> (f64, String) {
    let album = match mode {
        Gain::Off => return (1.0, String::new()),
        Gain::Album => true,
        Gain::Auto => !shuffle,
        Gain::Track => false,
    };
    crate::rg::factor(tags, album, true).unwrap_or_else(|| (1.0, "no ReplayGain info".into()))
}

/// Whether both are the same piece of the same file.
fn same_audio(a: &Track, b: &Track) -> bool {
    a.path == b.path && a.subtrack == b.subtrack && a.start == b.start && a.end == b.end
}

struct Engine {
    rx: Receiver<Cmd>,
    /// Commands that came while a track was being opened, for after that.
    waiting: VecDeque<Cmd>,
    etx: Sender<Event>,
    queue: Queue,
    /// The output device in use: the HDMI device, or the System output's.
    device: String,
    /// The HDMI device and the bitstreams it accepts, kept while another output is chosen.
    hdmi: (String, Vec<String>),
    buffer_ms: u32,
    cur: Option<(usize, Ahead)>,
    /// The track last told of, whatever the output; None once it was told that nothing plays.
    track: std::cell::RefCell<Option<Arc<Track>>>,
    /// The track that comes next, opened while the end of the current one is still to be heard: opening
    /// one can take longer than the device's buffer lasts.
    next: Option<(Arc<Track>, Opening)>,
    /// Compressed formats the sink accepts as a bitstream.
    sink: Vec<String>,
    out: Option<DeviceOut>,
    /// When the device was last opened again as it had gone away.
    reopened: Option<Instant>,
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
    /// Volume trim in dB per channel id, and the linear factors for the open output's channels
    /// in stream order (empty while every one is 0 dB, or for a bitstream).
    chan_db: std::collections::HashMap<i32, f64>,
    chan_factor: Vec<f64>,
    /// The current track is DTS inside PCM, for the amp to decode: no trims, as for a bitstream.
    raw_dts: bool,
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
    /// The playing track was taken out of the queue: the current index is then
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
    /// URL path of a follow-on that was taken back, with nothing in its place: the renderer may go on to it all the same.
    withdrawn: Option<String>,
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

/// Nothing comes for the device now. In exclusive mode Windows' would repeat what it played last once it runs dry: it stops
/// before that, and goes on when it is full again.
fn hold(out: &mut Option<DeviceOut>) {
    if let Some(o) = out.as_mut().filter(|o| cfg!(windows) && o.delay_secs() < 3.0 * LOOK.as_secs_f64()) {
        o.pause(true);
    }
}

impl Engine {
    /// One that plays nothing yet, for the HDMI device `device`, which accepts the bitstreams `sink`.
    fn idle(rx: Receiver<Cmd>, etx: Sender<Event>, queue: Queue, device: String, sink: Vec<String>, buffer_ms: u32) -> Self {
        Engine {
            rx, waiting: VecDeque::new(), etx, queue, hdmi: (device.clone(), sink.clone()), device, buffer_ms, cur: None, track: Default::default(), next: None, sink, out: None,
            reopened: None, paused: false, toggled: None, dlna: false, link: None, renderer: None, remote: None, shuffle: false, order: Vec::new(),
            pipewire: false, gain_mode: Gain::Off, gain: 1.0, gain_info: String::new(),
            chan_db: Default::default(), chan_factor: Vec::new(), raw_dts: false,
            volume: None, volume_check: Instant::now(),
            phone: false, phone_client: String::new(), phone_quality: Quality::High, phone_server: None, phone_now: None,
            phone_gen: 0, last_pos: std::cell::Cell::new(0.0), gone: std::cell::Cell::new(false),
        }
    }

    /// Make `order` a random permutation of the queue that starts with `current`.
    fn sync_order(&mut self, current: usize) {
        let len = self.queue.len();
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
        let queue = &self.queue;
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
        let Some(track) = self.queue.get(idx).cloned() else { return Ok(None) };
        let run = self.sacd_run(idx);
        let tracks: Vec<Arc<Track>> = run.iter().filter_map(|i| self.queue.get(*i).cloned()).collect();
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
            return self.remote_stop();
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
                self.remote = Some(Remote { idx, next: None, withdrawn: None, span, part: 0, started: now, seen_playing: false, failures: 0, answered: now });
                self.emit(Event::TrackStarted(self.queue[idx].clone(), info));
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
            let before = std::mem::replace(&mut r.next, next);
            if r.next.is_some() {
                r.withdrawn = None;
            } else if let Some((_, path, _)) = before {
                // Nothing comes next any more, but the renderer still holds what was to.
                r.withdrawn = Some(path);
                if let Some((renderer, _)) = &self.link {
                    let _ = renderer.clear_next();
                }
            }
        }
    }

    fn remote_stop(&mut self) {
        if let (Some(_), Some((r, _))) = (self.remote.take(), self.link.as_ref()) {
            let _ = r.stop();
        }
        self.paused = false;
        self.emit(Event::Stopped);
    }

    /// The renderer may have gone on to the track queued on it since it was last asked: that is noticed before another is queued.
    fn handed_over(&mut self) {
        if self.remote.as_ref().is_some_and(|r| r.next.is_some()) {
            self.remote_poll();
        }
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
                let track = self.queue[idx].clone();
                let info = format!("{} | gapless → DLNA {}", track.codec.to_uppercase(), r.label());
                self.emit(Event::TrackStarted(track, info));
                return self.remote_queue_next();
            }
        }
        if rem.withdrawn.as_ref().is_some_and(|path| pos.uri.contains(path)) {
            // It went on to a track that was taken back: the one before is over.
            let cur = rem.idx;
            let next = self.following(cur);
            if self.queue.len() > next {
                return self.remote_start(next);
            }
            return self.remote_stop();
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
                    let track = self.queue[i].clone();
                    let info = format!("{} | native DSD, one stream (no gap) → DLNA {}", track.codec.to_uppercase(), r.label());
                    self.emit(Event::TrackStarted(track, info));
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
                    if ended && self.queue.len() > next {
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
            Cmd::Play(q, i) => {
                self.order.clear();
                self.queue = q;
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
            Cmd::Seek(_, secs) => {
                if let (Some(rem), Some(r)) = (&self.remote, r) {
                    // Within a stream of several tracks, from where this track starts in it.
                    let at = rem.span.get(rem.part).map(|p| p.at).unwrap_or(0.0);
                    match r.seek(at + secs) {
                        Ok(()) => self.emit(Event::Position(secs)),
                        Err(e) => self.emit(Event::Error(format!("{e:#}"))),
                    }
                }
            }
            // `handle` has done the rest.
            _ => {}
        }
    }

    /// Hand track `idx` to the phone, starting `at` seconds in.
    fn phone_start(&mut self, idx: usize, at: f64) {
        self.gone.set(false);
        let Some(track) = self.queue.get(idx).cloned() else { return self.phone_stop() };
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
        // (0 where the length isn't known.)
        let at = if track.duration > 0.0 { at.clamp(0.0, (track.duration - 0.5).max(0.0)) } else { at.max(0.0) };
        self.phone_gen += 1;
        let open = self.phone_now.as_ref().filter(|n| how == Load::Seek && n.stream.seekable).map(|n| &n.stream.path);
        let item = match open {
            // The phone has the file open and seeks in it, as the address is the same up to the `?`. What follows makes
            // older apps, which compare all of it, open the file again: they would miss its end after a seek.
            Some(path) => PhoneItem {
                path: format!("{}?gen={}", path.split('?').next().unwrap_or_default(), self.phone_gen), seekable: true, how: String::new(),
            },
            None => server.publish_phone(&track, self.phone_quality, at),
        };
        let stream = PhoneStream {
            client: self.phone_client.clone(), gen: self.phone_gen, port: server.port, path: item.path, start: at, seekable: item.seekable,
            quality: self.phone_quality,
        };
        // Starting a track plays it; the same one again (new quality) stays paused.
        let paused = self.paused && how != Load::New;
        self.phone_now = Some(OnPhone { idx, track: track.clone(), stream: stream.clone(), since: Instant::now(), heard: None, position: at });
        self.emit(Event::Phone(Some(stream)));
        // The status line names the stream, but not that of a track taken out of the queue: it would count as one in it again.
        if how == Load::New || (how == Load::Again && !self.gone.get()) {
            let q = match self.phone_quality {
                Quality::Low => "low quality",
                Quality::High => "high quality",
            };
            let info = format!("{} → {} → phone, {q}", track.codec.to_uppercase(), item.how);
            self.emit(Event::TrackStarted(track, info));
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
            Cmd::Play(q, i) => {
                self.order.clear();
                self.queue = q;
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
            Cmd::Seek(_, secs) => {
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

    /// Whether a track is to be played with its ReplayGain, so that its tags are needed.
    fn gained(&self, t: &Track) -> bool {
        let disc = crate::metabase::handles(t);
        self.pipewire && self.gain_mode != Gain::Off && (t.subtrack == 0 || disc) && !t.path.to_lowercase().ends_with(".cue")
    }

    /// `replaygain` for the track that `dec` plays. Its tags were read as it was opened, unless they weren't wanted then.
    fn track_gain(&self, t: &Track, dec: &mut Ahead) -> (f64, String) {
        // The decoder may have turned it down already.
        let turned = dec.turned;
        if !self.gained(t) {
            return (1.0 / turned, String::new());
        }
        let (gain, said) = match dec.tags.get_or_insert_with(|| crate::tags::read_t(t)) {
            Ok(tags) => replaygain(tags, self.gain_mode, self.shuffle),
            Err(_) => (1.0, String::new()),
        };
        (gain / turned, said)
    }

    /// What a track's tags are asked as it is opened: None where they don't count.
    fn asked(&self, t: &Track) -> Option<impl Fn(&crate::titlefmt::Fields) -> f64 + Send + 'static> {
        let (mode, shuffle) = (self.gain_mode, self.shuffle);
        self.gained(t).then_some(move |tags: &crate::titlefmt::Fields| replaygain(tags, mode, shuffle).0)
    }

    /// Work out the per-channel factors for the open output.
    fn refresh_channel_gain(&mut self) {
        self.chan_factor.clear();
        let Some(out) = self.out.as_ref() else { return };
        if out.fmt.spdif.is_some() || self.raw_dts {
            return;
        }
        let f: Vec<f64> = out.fmt.channel_ids().iter().map(|id| 10f64.powf(self.chan_db.get(id).copied().unwrap_or(0.0) / 20.0)).collect();
        if f.iter().any(|g| *g != 1.0) {
            self.chan_factor = f;
        }
    }

    /// The open output's channels with their trims, for the window.
    fn channel_report(&self) -> Vec<(i32, f64)> {
        match self.out.as_ref() {
            Some(o) if o.fmt.spdif.is_none() && !self.raw_dts => o.fmt.channel_ids().into_iter().map(|id| (id, self.chan_db.get(&id).copied().unwrap_or(0.0))).collect(),
            _ => Vec::new(),
        }
    }

    fn emit(&self, e: Event) {
        match &e {
            Event::Position(p) => self.last_pos.set(*p),
            Event::TrackStarted(..) | Event::Stopped => {
                self.last_pos.set(0.0);
                self.gone.set(false);
                self.track.replace(if let Event::TrackStarted(t, _) = &e { Some(t.clone()) } else { None });
            }
            _ => {}
        }
        let _ = self.etx.send(e);
    }

    fn stop(&mut self, discard: bool) {
        // Silence before the decoder's end, which may keep this waiting.
        self.close(discard);
        self.cur = None;
        self.next = None;
        self.paused = false;
        self.emit(Event::Stopped);
    }

    /// Lets go of the device. `discard`: without playing out what is queued in it.
    fn close(&mut self, discard: bool) {
        if let Some(mut o) = self.out.take() {
            if discard {
                o.flush();
            } else {
                o.drain();
            }
        }
    }

    /// Opens the device again where it has gone away, as Windows' does when its format or the default device changes, and goes on
    /// from what was heard last. Not when that was only just done, but always where the output `moved` by itself.
    fn reopen(&mut self, moved: bool) -> bool {
        let lately = !moved && self.reopened.is_some_and(|t| t.elapsed() < Duration::from_secs(10));
        let Some(fmt) = self.out.take().filter(|_| cfg!(any(windows, target_os = "macos")) && !lately).map(|o| o.fmt.clone()) else { return false };
        if !moved {
            self.reopened = Some(Instant::now());
        }
        // The new one may not be there at once.
        for wait in [0, 200, 400, 800] {
            std::thread::sleep(Duration::from_millis(wait));
            if let Ok(o) = DeviceOut::open(&self.device, &fmt, self.buffer_ms) {
                self.out = Some(o);
                let at = self.last_pos.get();
                // Where that can't be done only what the device held is missing.
                let _ = self.cur.as_mut().map(|(_, dec)| dec.seek(at, || true));
                return true;
            }
        }
        false
    }

    /// The next command: one that had to wait, or one that comes within `wait` (None: whenever it comes).
    fn command(&mut self, wait: Option<Duration>) -> Result<Cmd, RecvTimeoutError> {
        match (self.waiting.pop_front(), wait) {
            (Some(cmd), _) => Ok(cmd),
            (_, Some(wait)) => self.rx.recv_timeout(wait),
            _ => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        }
    }

    /// Where the track playing is in the queue (see `gone`).
    fn index(&self) -> Option<usize> {
        self.cur.as_ref().map(|c| c.0).or(self.remote.as_ref().map(|r| r.idx)).or(self.phone_now.as_ref().map(|n| n.idx))
    }

    /// Waits until `track`, at `idx`, is open, but not where a command wants something else: then what is to be played instead.
    fn opened(&mut self, idx: &mut usize, track: &Track, opening: &mut Opening) -> Result<anyhow::Result<Ahead>, Option<usize>> {
        loop {
            while let Ok(cmd) = self.rx.try_recv() {
                let other = match cmd {
                    // Another output is chosen first, which ends all this.
                    Cmd::Next | Cmd::Prev | Cmd::Play(..) if self.waiting.iter().any(|c| matches!(c, Cmd::Output(_))) => {
                        self.waiting.push_back(cmd);
                        return Err(None);
                    }
                    Cmd::Next => Some(self.following(*idx)),
                    Cmd::Prev => Some(self.preceding(*idx)),
                    Cmd::Play(q, i) => {
                        self.order.clear();
                        self.queue = q;
                        Some(i)
                    }
                    Cmd::Stop => None,
                    Cmd::Quit(_) => {
                        self.waiting.push_back(cmd);
                        None
                    }
                    Cmd::Queue(q) => {
                        self.order.clear();
                        let (i, gone) = placed(&self.queue, &q, *idx, false);
                        self.queue = q;
                        if !gone {
                            *idx = i;
                            continue;
                        }
                        Some(i)
                    }
                    Cmd::Add(more) => {
                        self.queue.extend(more);
                        continue;
                    }
                    // Meant for the track before, which is still shown and may still be heard: that one is played again, from there.
                    Cmd::Seek(id, _) if id != 0 && id != track.id => {
                        let shown = self.track.borrow().as_ref().is_some_and(|t| t.id == id);
                        let Some(i) = self.queue.iter().position(|t| shown && t.id == id) else { continue };
                        self.waiting.push_back(cmd);
                        return Err(Some(i));
                    }
                    Cmd::Shuffle(on) => {
                        self.shuffle = on;
                        self.order.clear();
                        continue;
                    }
                    cmd => {
                        self.waiting.push_back(cmd);
                        continue;
                    }
                };
                // These were meant for this track.
                self.waiting.retain(|c| !matches!(c, Cmd::TogglePause | Cmd::Pause(_) | Cmd::Seek(..)));
                return Err(other);
            }
            if let Some(opened) = opening.within(LOOK) {
                return Ok(opened);
            }
            hold(&mut self.out);
        }
    }

    /// Start the track at `idx`. `discard` drops queued audio (user action) instead of
    /// letting it play out (natural track transition).
    fn start(&mut self, mut idx: usize, mut discard: bool) {
        self.gone.set(false);
        // Its decoding would slow down the next one's.
        self.cur = None;
        // Android tells what is connected now, which may have changed.
        if cfg!(target_os = "android") && !self.pipewire {
            self.sink = crate::output::passthrough_codecs(&self.device);
        }
        loop {
            let Some(track) = self.queue.get(idx).cloned() else { return self.stop(discard) };
            let opening = match self.next.take() {
                Some((t, opening)) if same_audio(&t, &track) => Ok(opening),
                _ => Ahead::begin(&track, &self.sink, self.asked(&track)),
            };
            let opened = match opening.map(|mut o| self.opened(&mut idx, &track, &mut o)) {
                Ok(Ok(opened)) => opened,
                Ok(Err(Some(other))) => {
                    (idx, discard) = (other, true);
                    continue;
                }
                Ok(Err(None)) => return self.stop(true),
                Err(e) => Err(e),
            };
            let mut dec = match opened {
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
                // macOS' devices get their old format back once barfoo is done with them, not between tracks.
                #[cfg(all(target_os = "macos", not(test)))]
                if let Some(o) = self.out.as_mut() {
                    o.followed();
                }
                self.close(discard);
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
            (self.gain, self.gain_info) = self.track_gain(&track, &mut dec);
            self.raw_dts = dec.raw_dts();
            self.refresh_channel_gain();
            self.emit(Event::Channels(self.channel_report()));
            let info = if self.gain_info.is_empty() { info } else { format!("{info} | ReplayGain: {}", self.gain_info) };
            self.cur = Some((idx, dec));
            self.paused = false;
            self.emit(Event::TrackStarted(track, info));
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
        let track = self.queue.get(idx).cloned();
        self.next = track.and_then(|t| Some((t.clone(), Ahead::begin(&t, &self.sink, self.asked(&t)).ok()?)));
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
        if let Cmd::Queue(q) = cmd {
            self.handed_over();
            // Another track may come next now.
            self.next = None;
            self.order.clear();
            let old = std::mem::replace(&mut self.queue, q);
            let Some(at) = self.index() else { return };
            let (i, gone) = placed(&old, &self.queue, at, self.gone.get());
            self.gone.set(gone);
            if let Some(n) = self.phone_now.as_mut() {
                n.idx = i;
            }
            if let Some(cur) = self.cur.as_mut() {
                cur.0 = i;
            }
            if let Some(r) = self.remote.as_mut() {
                r.idx = i;
                // Where the tracks of the stream playing are now.
                for p in r.span.iter_mut() {
                    p.idx = self.queue.iter().position(|t| t.id == p.id);
                }
                // The follow-on the renderer holds may no longer be the next row.
                self.remote_queue_next();
            }
            return;
        }
        if let Cmd::Add(more) = cmd {
            return self.queue.extend(more);
        }
        // A renderer near the end of its track may play the next one already.
        if matches!(cmd, Cmd::Seek(..)) && self.track.borrow().as_ref().is_some_and(|t| self.last_pos.get() + 2.0 > t.duration) {
            self.handed_over();
        }
        // Meant for another track than the one playing, which wasn't shown yet: not for this one.
        if matches!(cmd, Cmd::Seek(id, _) if id != 0 && self.track.borrow().as_ref().is_none_or(|t| t.id != id)) {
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
            let resume = self.index().filter(|_| o == Out::Phone && !self.phone && !self.gone.get()).map(|i| (i, self.last_pos.get()));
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
                Out::PipeWire if cfg!(target_os = "macos") => "macOS (system output)".to_string(),
                Out::PipeWire if cfg!(target_os = "android") => "Android (system output)".to_string(),
                Out::PipeWire => "PipeWire (system output)".to_string(),
                Out::Hdmi if cfg!(any(windows, target_os = "macos")) => format!("{} (exclusive)", self.device),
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
            if self.gain_mode == Gain::Off {
                // It was opened without its tags.
                self.next = None;
            }
            self.gain_mode = g;
            // A track taken out of the queue keeps its gain: its index is another track's.
            let track = self.cur.as_ref().filter(|_| !self.gone.get()).and_then(|(i, _)| self.queue.get(*i).cloned());
            if let Some(t) = track {
                if let Some((i, mut dec)) = self.cur.take() {
                    (self.gain, self.gain_info) = self.track_gain(&t, &mut dec);
                    self.cur = Some((i, dec));
                }
            }
            return;
        }
        if let Cmd::ChannelGain(list) = cmd {
            for (id, db) in list {
                // 0 dB is no entry: it must not leave a trace that stops the fast path.
                if db == 0.0 { self.chan_db.remove(&id) } else { self.chan_db.insert(id, db.clamp(-60.0, 12.0)) };
            }
            self.refresh_channel_gain();
            return;
        }
        if let Cmd::Pause(on) = cmd {
            if on != self.paused {
                self.handle(Cmd::TogglePause);
            }
            return;
        }
        if let Cmd::Shuffle(on) = cmd {
            self.handed_over();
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
            Cmd::Output(_) | Cmd::Renderer(_) | Cmd::Shuffle(_) | Cmd::ReplayGain(_) | Cmd::ChannelGain(_) | Cmd::Quit(_) | Cmd::Volume(_) | Cmd::Mute(_) | Cmd::Queue(_)
            | Cmd::Add(_) | Cmd::PhoneTarget { .. } | Cmd::PhoneReport { .. } | Cmd::Pause(_) => {}
            Cmd::Play(q, i) => {
                self.order.clear();
                self.queue = q;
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
            Cmd::Seek(_, secs) => {
                let Some((_, dec)) = self.cur.as_mut() else { return };
                let (out, rx, waiting) = (&mut self.out, &self.rx, &mut self.waiting);
                // Not where another one came meanwhile, as when a slider is drawn, or something that ends this track.
                let sought = dec.seek(secs, || {
                    hold(out);
                    waiting.extend(rx.try_iter());
                    !waiting.iter().any(|c| matches!(c, Cmd::Seek(..) | Cmd::Stop | Cmd::Next | Cmd::Prev | Cmd::Play(..) | Cmd::Quit(_)))
                });
                match sought {
                    Some(Ok(())) => {
                        if let Some(o) = self.out.as_mut() {
                            o.flush();
                        }
                        self.emit(Event::Position(secs));
                    }
                    Some(Err(e)) => self.emit(Event::Error(format!("seek: {e:#}"))),
                    None => {}
                }
            }
        }
    }

    fn run(mut self) {
        loop {
            if self.phone {
                match self.command(Some(Duration::from_millis(500))) {
                    Ok(cmd) => self.handle(cmd),
                    Err(RecvTimeoutError::Timeout) => self.phone_poll(),
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                continue;
            }
            if self.dlna {
                match self.command(Some(Duration::from_millis(500))) {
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
            match self.command(active.then_some(Duration::ZERO)) {
                Ok(cmd) => {
                    self.handle(cmd);
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            let (idx, dec) = self.cur.as_mut().unwrap();
            let idx = *idx;
            let Some(got) = dec.within(LOOK) else {
                hold(&mut self.out);
                continue;
            };
            match got {
                Ok(Some(mut chunk)) => {
                    if self.gain != 1.0 || !self.chan_factor.is_empty() {
                        scale(&mut chunk.data, self.gain, &self.chan_factor);
                    }
                    let out = self.out.as_mut().unwrap();
                    let frames = chunk.data.len() / out.fmt.channels as usize;
                    if let Err(e) = out.write(&chunk.data) {
                        if !self.reopen(e.is::<Moved>()) {
                            self.emit(Event::Error(format!("output: {e:#}")));
                            self.stop(true);
                        }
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
mod channel_gain_tests {
    use super::scale;

    #[test]
    fn unity_is_untouched() {
        let mut d = vec![i32::MIN, -1, 0, 1, 12345, i32::MAX];
        let before = d.clone();
        scale(&mut d, 1.0, &[1.0, 1.0]);
        assert_eq!(d, before);
    }

    #[test]
    fn rounded_as_the_plain_formula() {
        let mut data: Vec<i32> = (0..6_000i32).map(|i| i.wrapping_mul(1_664_525).wrapping_add(1_013_904_223)).collect();
        data.extend([i32::MIN, i32::MAX, 0, -1, 1, i32::MIN + 1, 3, -3, 5, -5, 7, -7]);
        for (gain, factors) in [(0.5, &[][..]), (0.7311, &[]), (1.0, &[1.0, 0.5]), (2.7, &[1.0, 0.3, 1.0, 1.0, 0.99, 3.0]), (0.5, &[2.0, 1.0]), (0.25, &[1.0; 6]), (0.0, &[]), (1e30, &[])] {
            let mut got = data.clone();
            scale(&mut got, gain, factors);
            for (i, (v, was)) in got.iter().zip(&data).enumerate() {
                let f = gain * factors.get(i % factors.len().max(1)).unwrap_or(&1.0);
                let want = if f == 1.0 { *was } else { (*was as f64 * f).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32 };
                assert_eq!(*v, want, "{was} by {f}");
            }
        }
    }

    #[test]
    fn one_channel_only() {
        // Stereo, right channel halved (-6.02 dB).
        let half = 10f64.powf(-6.0206 / 20.0);
        let mut d = vec![1000, 1000, -2000, -2000, 0, 0];
        scale(&mut d, 1.0, &[1.0, half]);
        assert_eq!(d, vec![1000, 500, -2000, -1000, 0, 0]);
    }

    #[test]
    fn replaygain_and_trim_together_and_clipping() {
        let mut d = vec![1 << 20, 1 << 20, i32::MAX, i32::MIN];
        scale(&mut d, 0.5, &[1.0, 2.0]);
        assert_eq!(d, vec![1 << 19, 1 << 20, i32::MAX / 2 + 1, i32::MIN]);
        let mut e = vec![i32::MAX, i32::MIN];
        scale(&mut e, 1.0, &[2.0, 2.0]);
        assert_eq!(e, vec![i32::MAX, i32::MIN]);
        // No factors: the plain ReplayGain gain.
        let mut f = vec![100, -100];
        scale(&mut f, 0.5, &[]);
        assert_eq!(f, vec![50, -50]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{Decoder, PcmFormat, Stream};
    use std::sync::Mutex;

    /// What was heard from a device, each time that it was opened.
    type Heard = Vec<(PcmFormat, Vec<i32>)>;
    static HEARD: Mutex<Vec<(String, Heard)>> = Mutex::new(Vec::new());

    fn heard<T>(device: &str, f: impl FnOnce(&mut Heard) -> T) -> T {
        let mut all = HEARD.lock().unwrap_or_else(|e| e.into_inner());
        let at = all.iter().position(|h| h.0 == device).unwrap_or(all.len());
        if at == all.len() {
            all.push((device.to_string(), Vec::new()));
        }
        f(&mut all[at].1)
    }

    /// Stands in for a device: what it was given is heard as more comes than it holds. One called `lost` goes away the first
    /// time, after a second.
    pub struct DeviceOut {
        device: String,
        pub fmt: PcmFormat,
        pub sample_format: &'static str,
        holds: usize,
        queued: VecDeque<i32>,
    }

    impl DeviceOut {
        pub fn open(device: &str, fmt: &PcmFormat, buffer_ms: u32) -> anyhow::Result<Self> {
            heard(device, |h| h.push((fmt.clone(), Vec::new())));
            let holds = (fmt.rate * buffer_ms / 1000) as usize * fmt.channels as usize;
            Ok(DeviceOut { device: device.into(), fmt: fmt.clone(), sample_format: "", holds, queued: VecDeque::new() })
        }
        fn play(&mut self, keep: usize) {
            let n = self.queued.len().saturating_sub(keep);
            heard(&self.device, |h| h.last_mut().unwrap().1.extend(self.queued.drain(..n)));
        }
        pub fn write(&mut self, samples: &[i32]) -> anyhow::Result<()> {
            if self.device == "lost" && heard(&self.device, |h| h.len() == 1 && h[0].1.len() > (self.fmt.rate * 2) as usize) {
                anyhow::bail!("it has gone");
            }
            self.queued.extend(samples);
            self.play(self.holds);
            Ok(())
        }
        pub fn delay_secs(&self) -> f64 {
            (self.queued.len() / self.fmt.channels as usize) as f64 / self.fmt.rate as f64
        }
        pub fn pause(&mut self, _on: bool) {}
        pub fn flush(&mut self) {
            self.queued.clear();
        }
        pub fn drain(&mut self) {
            self.play(0);
        }
    }

    /// Two-channel FLACs of three seconds, of these rates, with their samples.
    fn files(dir: &std::path::Path, rates: &[u32]) -> (Vec<Arc<Track>>, Vec<Vec<i32>>) {
        rates
            .iter()
            .enumerate()
            .map(|(i, rate)| {
                let path = dir.join(format!("{i}.flac"));
                let samples: Vec<i32> = (0..rate * 6).map(|k| (((k + 1) * (i as u32 * 2 + 7919)) << 16) as i32).collect();
                crate::testing::flac(&path, &samples, *rate, 2, 16);
                (Arc::new(Track { id: i as i64 + 1, path: path.to_str().unwrap().into(), ..Default::default() }), samples)
            })
            .unzip()
    }

    fn play(tracks: &[Arc<Track>], at: usize) -> Cmd {
        Cmd::Play(tracks.to_vec(), at)
    }

    /// Carries out these commands, which are all there at the beginning, up to the end. What was heard, and the ids of the tracks told of.
    fn played(device: &str, commands: Vec<Cmd>) -> (Heard, Vec<i64>) {
        let ((tx, rx), (etx, events)) = (channel(), channel());
        let e = Engine::idle(rx, etx, Vec::new(), device.into(), Vec::new(), 500);
        commands.into_iter().for_each(|c| tx.send(c).unwrap());
        let playing = std::thread::spawn(move || e.run());
        let mut started = Vec::new();
        for e in events.iter() {
            match e {
                Event::TrackStarted(t, _) => started.push(t.id),
                Event::Stopped => break,
                _ => {}
            }
        }
        drop(tx);
        playing.join().unwrap();
        (heard(device, std::mem::take), started)
    }

    #[test]
    fn tracks_follow_without_a_gap() {
        let dir = crate::testing::Folder::new("gapless");
        let (mut tracks, samples) = files(&dir, &[8000, 8000, 8000, 11025, 8000]);
        // One that isn't there is passed over.
        tracks.insert(2, Arc::new(Track { id: 9, path: dir.join("none.flac").to_str().unwrap().into(), ..Default::default() }));
        let (heard, started) = played("gapless", vec![play(&tracks, 0)]);
        assert_eq!(started, [1, 2, 3, 4, 5]);
        // The device is opened again only for another format, and all is heard.
        assert_eq!(heard.iter().map(|h| h.0.rate).collect::<Vec<_>>(), [8000, 11025, 8000]);
        assert!(heard[0].1 == samples[..3].concat() && heard[1].1 == samples[3] && heard[2].1 == samples[4]);
    }

    /// A track queued on the renderer is taken back when nothing comes next any more, and a renderer that plays it all the same is stopped.
    #[test]
    fn a_track_taken_out_is_not_gone_on_to() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, asked) = channel();
        std::thread::spawn(move || {
            for c in listener.incoming() {
                let (mut c, mut request, mut part) = (c.unwrap(), String::new(), [0u8; 1024]);
                while !request.contains("</s:Envelope>") {
                    let n = c.read(&mut part).unwrap();
                    assert!(n > 0);
                    request.push_str(&String::from_utf8_lossy(&part[..n]));
                }
                let reply = "<CurrentTransportState>PLAYING</CurrentTransportState><TrackURI>http://host/t/2.flac</TrackURI>";
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}", reply.len());
                let _ = tx.send(request);
            }
        });
        let (etx, events) = channel();
        let mut e = Engine::idle(channel().1, etx, vec![Arc::new(Track::default())], "renderer".into(), Vec::new(), 500);
        e.link = Some((Renderer::at(addr), Server::idle()));
        let (now, next) = (Instant::now(), Some((1, "/t/2.flac".to_string(), Vec::new())));
        e.remote = Some(Remote { idx: 0, next, withdrawn: None, span: Vec::new(), part: 0, started: now, seen_playing: true, failures: 0, answered: now });
        e.remote_queue_next();
        let request = asked.recv().unwrap();
        assert!(request.contains("#SetNextAVTransportURI") && request.contains("<NextURI></NextURI>"), "{request}");
        e.remote_poll();
        assert!(e.remote.is_none() && matches!(events.try_recv(), Ok(Event::Stopped)));
    }

    /// Commands that come while a track is being opened do what they do afterwards.
    #[test]
    fn commands_at_the_beginning() {
        let dir = crate::testing::Folder::new("commands");
        let (tracks, samples) = files(&dir, &[8000, 8000, 8000]);
        let second = 16000;
        let from = |track: usize, secs: usize| [&samples[track][secs * second..], &samples[track + 1..].concat()].concat();
        for (i, (commands, sound, first)) in [
            (vec![play(&tracks, 0), Cmd::Seek(1, 2.0)], from(0, 2), 1),
            (vec![play(&tracks, 0), Cmd::Pause(true), Cmd::Seek(0, 1.0), Cmd::TogglePause], from(0, 1), 1),
            (vec![play(&tracks, 0), Cmd::Next], from(1, 0), 2),
            (vec![play(&tracks, 0), Cmd::Seek(1, 1.0), Cmd::TogglePause, Cmd::Next, Cmd::Next, Cmd::Seek(3, 2.0)], from(2, 2), 3),
            (vec![play(&tracks, 2), Cmd::Prev], from(1, 0), 2),
            (vec![play(&tracks, 0), play(&tracks, 2)], from(2, 0), 3),
            // At the end, and after it.
            (vec![play(&tracks, 1), Cmd::Seek(2, 3.0)], from(2, 0), 2),
            (vec![play(&tracks, 1), Cmd::Seek(2, 100.0)], from(2, 0), 2),
            // Meant for another track; and tracks that are added, and taken out above.
            (vec![play(&tracks, 1), Cmd::Seek(3, 2.0)], from(1, 0), 2),
            (vec![play(&tracks[..2], 1), Cmd::Queue(vec![tracks[1].clone()]), Cmd::Add(vec![tracks[2].clone()])], from(1, 0), 2),
        ]
        .into_iter()
        .enumerate()
        {
            let (heard, started) = played(&format!("commands {i}"), commands);
            // Next, Prev and Play may come before or after the first track is open.
            assert!(started.contains(&first), "{i}: {started:?}");
            assert!(heard.iter().flat_map(|h| &h.1).eq(&sound), "{i}: {started:?}");
        }
        for commands in [vec![play(&tracks, 0), Cmd::Stop], vec![play(&tracks, 0), Cmd::Next, Cmd::Quit(channel().0)], vec![play(&tracks, 7)]] {
            assert!(played("stopped", commands).0.iter().all(|h| h.1.is_empty()));
        }
    }

    #[test]
    fn a_track_that_takes_long_to_open_keeps_nobody() {
        let dir = crate::testing::Folder::new("slow");
        let (tracks, _) = files(&dir, &[8000, 8000, 8000]);
        let (tx, rx) = channel();
        let mut e = Engine::idle(rx, channel().0, tracks.clone(), "slow".into(), Vec::new(), 500);
        let (go, wait) = channel::<()>();
        let path = tracks[1].path.clone();
        let mut opening = Ahead::start(move || {
            let _ = wait.recv();
            Ok((Stream::Pcm(Decoder::open(&path, 0)?), None, 1.0))
        })
        .unwrap();
        let mut told = |commands: Vec<Cmd>| {
            commands.into_iter().for_each(|c| tx.send(c).unwrap());
            e.queue = tracks.clone();
            let mut idx = 1;
            let other = e.opened(&mut idx, &tracks[1], &mut opening).err();
            (other, idx, std::mem::take(&mut e.waiting).len())
        };
        assert_eq!(told(vec![Cmd::Stop]), (Some(None), 1, 0));
        assert_eq!(told(vec![Cmd::Seek(2, 1.0), Cmd::Mute(true), Cmd::Next]), (Some(Some(2)), 1, 1));
        assert_eq!(told(vec![Cmd::Pause(true), Cmd::Prev]), (Some(Some(0)), 1, 0));
        assert_eq!(told(vec![Cmd::Output(Out::Hdmi), play(&tracks, 0)]), (Some(None), 1, 2));
        assert_eq!(told(vec![Cmd::Quit(channel().0)]), (Some(None), 1, 1));
        // The queue changes: the track is found again, or what comes after it.
        let queue = |ids: &[usize]| Cmd::Queue(ids.iter().map(|i| tracks[*i].clone()).collect());
        assert_eq!(told(vec![queue(&[0, 2, 1]), Cmd::Stop]), (Some(None), 2, 0));
        assert_eq!(told(vec![queue(&[1, 0, 2]), Cmd::Next]), (Some(Some(1)), 0, 0));
        assert_eq!(told(vec![queue(&[0, 2])]), (Some(Some(1)), 1, 0));
        // A seek in the track before, while that is still shown, goes back to it; one in any other is forgotten.
        assert_eq!(told(vec![Cmd::Seek(1, 1.0), Cmd::Stop]), (Some(None), 1, 0));
        e.track.replace(Some(tracks[0].clone()));
        [Cmd::Seek(3, 1.0), Cmd::Seek(1, 1.0)].into_iter().for_each(|c| tx.send(c).unwrap());
        assert_eq!(e.opened(&mut 1, &tracks[1], &mut opening).err(), Some(Some(0)));
        assert!(matches!(e.waiting.make_contiguous(), [Cmd::Seek(1, _)]));
        drop(go);
    }

    /// Where the device goes away it is opened again, and what it still held is played once more.
    #[test]
    #[cfg(windows)]
    fn a_device_that_comes_back() {
        let dir = crate::testing::Folder::new("lost");
        let (tracks, samples) = files(&dir, &[8000, 8000]);
        let (heard, _) = played("lost", vec![play(&tracks, 0)]);
        assert_eq!(heard.len(), 2);
        assert!([&heard[0].1[..], &heard[1].1].concat() == samples.concat());
    }

    #[test]
    fn replaygain_follows_its_mode() {
        let tags = [("replaygain_track_gain", "-6.0 dB"), ("replaygain_album_gain", "-12.0 dB")].map(|(k, v)| (k.to_string(), v.to_string())).into();
        let db = |mode, shuffle| (20.0 * replaygain(&tags, mode, shuffle).0.log10()).round();
        assert_eq!([db(Gain::Off, false), db(Gain::Track, false), db(Gain::Album, true)], [0.0, -6.0, -12.0]);
        assert_eq!([db(Gain::Auto, false), db(Gain::Auto, true)], [-12.0, -6.0]);
        assert_eq!(replaygain(&Default::default(), Gain::Album, false), (1.0, "no ReplayGain info".to_string()));
    }

    #[test]
    fn where_the_playing_track_went() {
        let t = |id| Arc::new(Track { id, ..Default::default() });
        let old: Vec<_> = (1..=5).map(t).collect();
        // Rows above it removed: it moved up.
        assert_eq!(placed(&old, &[t(1), t(3), t(4), t(5)], 2, false), (1, false));
        // A sort: found wherever it went.
        assert_eq!(placed(&old, &[t(5), t(3), t(4), t(2), t(1)], 2, false), (1, false));
        // Taken out: the track after it is next, at its new place.
        assert_eq!(placed(&old, &[t(1), t(2), t(4), t(5)], 2, false), (2, true));
        assert_eq!(placed(&old, &[t(1), t(5)], 2, false), (1, true));
        // Taken out with everything after it, or another list: nothing is next.
        assert_eq!(placed(&old, &[t(1), t(2)], 2, false), (2, true));
        assert_eq!(placed(&old, &[t(8), t(9)], 2, false), (2, true));
        // Taken out before: what comes next may move, too, or be taken out as well.
        assert_eq!(placed(&old, &[t(3), t(1)], 2, true), (0, true));
        assert_eq!(placed(&old, &[t(1), t(4)], 2, true), (1, true));
        assert_eq!(placed(&old, &old, 5, true), (5, true));
    }

    /// What was told of since this was last asked: the ids of the tracks, 0 for a stop.
    fn ids(events: &Receiver<Event>) -> Vec<i64> {
        events.try_iter().filter_map(|e| match e { Event::TrackStarted(t, _) => Some(t.id), Event::Stopped => Some(0), _ => None }).collect()
    }

    /// A renderer that only remembers the addresses it was given: of what it plays, and of what comes next.
    fn renderer() -> (Renderer, Arc<Mutex<[String; 2]>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uris = Arc::new(Mutex::new([String::new(), String::new()]));
        let (r, own) = (Renderer::at(listener.local_addr().unwrap()), uris.clone());
        std::thread::spawn(move || {
            for mut c in listener.incoming().flatten() {
                let (mut ask, mut some) = (Vec::new(), [0; 4096]);
                while !ask.ends_with(b"</s:Envelope>") {
                    match c.read(&mut some) {
                        Ok(n) if n > 0 => ask.extend(&some[..n]),
                        _ => break,
                    }
                }
                let ask = String::from_utf8(ask).unwrap();
                let mut uris = own.lock().unwrap();
                for (i, name) in ["<CurrentURI>", "<NextURI>"].iter().enumerate() {
                    if let Some((_, uri)) = ask.split_once(name) {
                        uris[i] = uri.split('<').next().unwrap().to_string();
                    }
                }
                let answer = format!("<CurrentTransportState>PLAYING</CurrentTransportState><TrackURI>{}</TrackURI><RelTime>0:00:01</RelTime>", uris[0]);
                let _ = write!(c, "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{answer}", answer.len());
            }
        });
        (r, uris)
    }

    /// The renderer goes on to the next track by itself, and the queue changes before that was noticed.
    #[test]
    fn a_renderer_that_has_gone_on() {
        let dir = crate::testing::Folder::new("renderer");
        let (tracks, _) = files(&dir, &[8000; 4]);
        let ((r, uris), (etx, events)) = (renderer(), channel());
        let link = Some((r, Server::idle()));
        let mut e = Engine { dlna: true, link, ..Engine::idle(channel().1, etx, Vec::new(), String::new(), Vec::new(), 500) };
        let places = |e: &Engine| e.remote.as_ref().map(|r| (r.idx, r.next.as_ref().map(|n| n.0)));
        let go_on = || uris.lock().unwrap().rotate_left(1);
        e.handle(play(&tracks, 1));
        assert_eq!((places(&e), ids(&events)), (Some((1, Some(2))), vec![2]));
        go_on();
        e.handle(Cmd::Queue(tracks[1..].to_vec()));
        assert_eq!((places(&e), ids(&events)), (Some((1, Some(2))), vec![3]));
        // A seek in the track before isn't one in this; nor is what was deleted played after it.
        go_on();
        e.handle(Cmd::Seek(3, 1.0));
        assert!(!events.try_iter().any(|e| matches!(e, Event::Position(_))));
        assert_eq!(places(&e), Some((2, None)));
        e.handle(Cmd::Queue(tracks[..3].to_vec()));
        assert_eq!((places(&e), e.gone.get()), (Some((3, None)), true));
    }

    /// Each knows the track playing by its id: a queue that changes just as the next one began doesn't bring that again.
    #[test]
    fn the_queue_changes_as_the_phone_goes_on() {
        let (mut e, events) = on_the_phone(Quality::High);
        let queue: Queue = (1..=5).map(|id| Arc::new(Track { id, ..(*e.queue[0]).clone() })).collect();
        e.handle(play(&queue, 1));
        report(&mut e, PhoneState::Ended);
        e.handle(Cmd::Queue(queue[1..].to_vec()));
        e.handle(Cmd::Seek(2, 50.0));
        assert_eq!(e.phone_now.as_ref().unwrap().position, 0.0);
        report(&mut e, PhoneState::Ended);
        // Taken out, and then what came after it, too.
        e.handle(Cmd::Queue([0, 1, 2, 4].map(|i| queue[i].clone()).to_vec()));
        e.handle(Cmd::Queue([4, 0, 1].map(|i| queue[i].clone()).to_vec()));
        report(&mut e, PhoneState::Ended);
        assert_eq!(ids(&events), [1, 2, 3, 4, 5]);
        // A place that isn't there: the phone is told to stop.
        e.handle(play(&[], 0));
        assert!(events.try_iter().any(|e| matches!(e, Event::Phone(None))));
        assert!(e.phone_now.is_none());
    }

    /// An engine on the phone output, with a WAV that isn't there in its queue, and what it tells.
    fn on_the_phone(quality: Quality) -> (Engine, Receiver<Event>) {
        let (etx, events) = channel();
        let track = Track { id: 1, path: "/none/a.wav".into(), codec: "pcm_s16le".into(), rate: 44100, bits: 16, channels: 2, duration: 100.0, ..Default::default() };
        let mut e = Engine { phone: true, phone_client: "app".into(), phone_quality: quality, ..Engine::idle(channel().1, etx, Vec::new(), String::new(), Vec::new(), 500) };
        e.handle(play(&[Arc::new(track)], 0));
        (e, events)
    }

    fn report(e: &mut Engine, state: PhoneState) {
        let gen = e.phone_gen;
        e.handle(Cmd::PhoneReport { client: "app".into(), gen, position: 1.0, state });
    }

    #[test]
    fn a_pause_asked_for_twice_is_a_pause() {
        let (mut e, events) = on_the_phone(Quality::Low);
        for on in [true, true, false, false, true] {
            e.handle(Cmd::Pause(on));
            assert_eq!(e.paused, on);
        }
        let told: Vec<bool> = events.try_iter().filter_map(|e| if let Event::Paused(p) = e { Some(p) } else { None }).collect();
        assert_eq!(told, [true, false, true]);
        // A pause made on the phone, whose report comes before the pause that the app sends.
        e.handle(play(&e.queue.clone(), 0));
        report(&mut e, PhoneState::Playing);
        report(&mut e, PhoneState::Paused);
        e.handle(Cmd::Pause(true));
        assert!(e.paused);
        // Nothing plays: nothing to pause.
        e.handle(Cmd::Stop);
        e.handle(Cmd::Pause(true));
        assert!(!e.paused);
    }

    /// The phone seeks in a file it has open, but opens another track, or an encoded stream, again.
    #[test]
    fn a_seek_on_the_phone_keeps_the_file() {
        let file = |e: &Engine| e.phone_now.as_ref().unwrap().stream.path.split('?').next().unwrap().to_string();
        let (mut e, _events) = on_the_phone(Quality::High);
        let (first, whole) = (file(&e), e.phone_now.as_ref().unwrap().stream.path.clone());
        for at in [30.0, 60.0] {
            let gen = e.phone_gen;
            e.handle(Cmd::Seek(1, at));
            let s = &e.phone_now.as_ref().unwrap().stream;
            assert!(s.gen > gen && s.start == at && s.seekable && s.path != whole);
            assert_eq!(file(&e), first);
        }
        // Its end is told with the new number.
        report(&mut e, PhoneState::Ended);
        assert!(e.phone_now.is_none());
        e.handle(play(&e.queue.clone(), 0));
        assert_ne!(file(&e), first);
        let (mut e, _events) = on_the_phone(Quality::Low);
        let first = file(&e);
        e.handle(Cmd::Seek(1, 30.0));
        assert_ne!(file(&e), first);
        assert!(e.phone_now.as_ref().unwrap().stream.path.ends_with("?start=30.000"));
    }
}
