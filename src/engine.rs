//! Playback thread: decodes the queue and feeds ALSA. Consecutive tracks with the same PCM
//! format share one open device stream, which is what makes playback gapless.

use crate::decode::Stream;
use crate::output::AlsaOut;
use crate::track::Track;
use crate::dlna::Renderer;
use crate::httpd::Server;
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
    /// Switch output. Stops playback.
    Output(Out),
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
    /// Exclusive, bit-perfect ALSA HDMI device (with bitstream passthrough).
    Hdmi,
    /// The desktop's sound server: PipeWire converts rate, channels and format for the sink.
    PipeWire,
    /// The network renderer.
    Dlna,
}

impl Out {
    /// In the order the drop-down shows them.
    pub const ALL: [Out; 3] = [Out::PipeWire, Out::Hdmi, Out::Dlna];

    pub fn key(self) -> &'static str {
        match self {
            Out::Hdmi => "hdmi",
            Out::PipeWire => "pipewire",
            Out::Dlna => "dlna",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Out::Hdmi => "HDMI (bit-perfect)",
            Out::PipeWire => "System (PipeWire)",
            Out::Dlna => "DLNA amp",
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
                    rx, etx, queue: q, hdmi: (device.clone(), sink.clone()), device, buffer_ms, cur: None, sink, out: None,
                    paused: false, dlna: false, link: None, remote: None, shuffle: false, order: Vec::new(),
                    pipewire: false, gain_mode: Gain::Off, gain: 1.0, gain_info: String::new(),
                    volume: None, volume_check: Instant::now(),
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

    /// Silence the output straight away, waiting briefly for it to happen.
    pub fn quit(&self) {
        let (tx, rx) = channel();
        if self.tx.send(Cmd::Quit(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_millis(1500));
        }
    }
}

struct Engine {
    rx: Receiver<Cmd>,
    etx: Sender<Event>,
    queue: Queue,
    /// The ALSA device in use: the HDMI device, or PipeWire's.
    device: String,
    /// The HDMI device and the bitstreams it accepts, kept while another output is chosen.
    hdmi: (String, Vec<String>),
    buffer_ms: u32,
    cur: Option<(usize, Stream)>,
    /// Compressed formats the sink accepts as a bitstream.
    sink: Vec<String>,
    out: Option<AlsaOut>,
    paused: bool,
    /// DLNA output selected; `link` is the renderer and our media server once found.
    dlna: bool,
    link: Option<(Renderer, Server)>,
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
}

/// What the renderer is playing on our behalf.
struct Remote {
    idx: usize,
    /// Track queued as the gapless follow-on: queue index, URL path and its span.
    next: Option<(usize, String, Span)>,
    /// When the renderer plays several SACD tracks as one stream: each track's queue index
    /// and where it starts in the stream (seconds). Empty for a stream of one track.
    span: Span,
    started: Instant,
    seen_playing: bool,
    failures: u32,
}

type Span = Vec<(usize, f64)>;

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
        for i in (1..rest.len()).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            rest.swap(i, (seed % (i as u64 + 1)) as usize);
        }
        self.order = std::iter::once(current).filter(|c| *c < len).chain(rest).collect();
    }

    /// Queue index to play after `idx` (an index past the end means "nothing left").
    fn following(&mut self, idx: usize) -> usize {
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
                Ok(o) if o.len() == run.len() => run.iter().zip(o).map(|(i, (_, at))| (*i, at)).collect(),
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let duration = match (span.last(), tracks.last()) {
            (Some((_, at)), Some(t)) => at + t.duration,
            _ => track.duration,
        };
        r.set_uri(next, &self.url(&p.path), p.mime, p.features, &track.display_title(), &track.artist, &track.album, duration)
            .map_err(|e| format!("{e:#}"))?;
        let how = if span.len() > 1 { format!("{} | tracks {}–{} as one stream", p.how, track.subtrack, last) } else { p.how };
        Ok(Some((p.path, format!("{} | {} → DLNA {}", track.codec.to_uppercase(), how, r.name), span)))
    }

    /// Find the renderer and start our media server, once.
    fn ensure_link(&mut self) -> bool {
        if self.link.is_none() {
            let found = crate::dlna::discover(crate::config::DLNA_RENDERER)
                .and_then(|r| Ok((r, Server::start(crate::config::DLNA_PORT)?)));
            match found {
                Ok(l) => self.link = Some(l),
                Err(e) => {
                    self.emit(Event::Error(format!("{e:#}")));
                    return false;
                }
            }
        }
        true
    }

    /// Read the amp's volume and mute, telling the window when they changed (also when they
    /// were changed on the amp or by another app).
    fn poll_volume(&mut self, force: bool) {
        self.volume_check = Instant::now() + Duration::from_secs(2);
        let Some((r, _)) = self.link.as_ref() else { return };
        let (Ok(v), Ok(m)) = (r.volume(), r.muted()) else { return };
        if force || self.volume != Some((v, m)) {
            self.volume = Some((v, m));
            self.emit(Event::Volume(v, m));
        }
    }

    fn remote_start(&mut self, idx: usize) {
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
                self.remote = Some(Remote { idx, next: None, span, started: Instant::now(), seen_playing: false, failures: 0 });
                self.emit(Event::TrackStarted(idx, info));
                self.remote_queue_next();
            }
            Ok(None) => self.remote_stop(),
            Err(e) => {
                self.emit(Event::Error(e));
                self.remote_stop();
            }
        }
    }

    /// Queue the following track on the renderer so it can join without a gap.
    fn remote_queue_next(&mut self) {
        // After the last track of the stream now playing.
        let Some(cur) = self.remote.as_ref().map(|r| r.span.last().map(|s| s.0).unwrap_or(r.idx)) else { return };
        let idx = self.following(cur);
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
        let (state, pos) = match (r.state(), r.position()) {
            (Ok(s), Ok(p)) => (s, p),
            _ => {
                rem.failures += 1;
                if rem.failures >= 6 {
                    self.remote = None;
                    self.emit(Event::Error("lost contact with the DLNA renderer".into()));
                    self.emit(Event::Stopped);
                }
                return;
            }
        };
        rem.failures = 0;
        if let Some((idx, path, span)) = rem.next.clone() {
            if pos.uri.contains(&path) {
                // The renderer moved on to the queued track by itself.
                rem.idx = idx;
                rem.next = None;
                rem.span = span;
                rem.started = Instant::now();
                let info = self.queue.lock().unwrap().get(idx).map(|t| t.codec.to_uppercase()).unwrap_or_default();
                let name = r.name.clone();
                self.emit(Event::TrackStarted(idx, format!("{info} | gapless → DLNA {name}")));
                return self.remote_queue_next();
            }
        }
        match state.as_str() {
            "PLAYING" => {
                rem.seen_playing = true;
                // In a stream of several tracks: which one is playing, and how far into it.
                let mut secs = pos.secs;
                let mut moved = None;
                if let Some(k) = rem.span.iter().rposition(|(_, at)| *at <= pos.secs + 0.25) {
                    let (i, at) = rem.span[k];
                    secs = (pos.secs - at).max(0.0);
                    if i != rem.idx {
                        rem.idx = i;
                        rem.started = Instant::now();
                        moved = Some(i);
                    }
                }
                if self.paused {
                    self.paused = false;
                    self.emit(Event::Paused(false));
                }
                if let Some(i) = moved {
                    let codec = self.queue.lock().unwrap().get(i).map(|t| t.codec.to_uppercase()).unwrap_or_default();
                    self.emit(Event::TrackStarted(i, format!("{codec} | native DSD, one stream (no gap) → DLNA {}", r.name)));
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
                    let at = rem.span.iter().find(|(i, _)| *i == rem.idx).map(|s| s.1).unwrap_or(0.0);
                    match r.seek(at + secs) {
                        Ok(()) => self.emit(Event::Position(secs)),
                        Err(e) => self.emit(Event::Error(format!("{e:#}"))),
                    }
                }
            }
            Cmd::Output(_) | Cmd::Shuffle(_) | Cmd::ReplayGain(_) | Cmd::Quit(_) | Cmd::Volume(_) | Cmd::Mute(_) | Cmd::Current(_) => {}
        }
    }

    fn select(&mut self, o: Out) {
        // Let go of the device so the next track opens the new one.
        self.out = None;
        self.dlna = o == Out::Dlna;
        self.pipewire = o == Out::PipeWire;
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
        if self.pipewire && !f.spdif {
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
        let num = |k: &str| tags.get(k).and_then(|v| v.trim().trim_end_matches("dB").trim().parse::<f64>().ok());
        let album = match self.gain_mode {
            Gain::Album => true,
            Gain::Auto => !self.shuffle,
            _ => false,
        };
        let (g, p, which) = match (album, num("replaygain_album_gain")) {
            (true, Some(g)) => (g, num("replaygain_album_peak"), "album"),
            _ => match num("replaygain_track_gain") {
                Some(g) => (g, num("replaygain_track_peak"), "track"),
                None => return (1.0, "no ReplayGain info".into()),
            },
        };
        let mut factor = 10f64.powf(g / 20.0);
        let mut note = format!("{which} gain {g:+.2} dB");
        if let Some(p) = p.filter(|p| *p > 0.0) {
            if factor * p > 1.0 {
                factor = 1.0 / p;
                note.push_str(&format!(", held to {:+.2} dB by the peak", 20.0 * factor.log10()));
            }
        }
        (factor, note)
    }

    fn emit(&self, e: Event) {
        let _ = self.etx.send(e);
    }

    fn stop(&mut self, discard: bool) {
        self.cur = None;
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
        loop {
            let track = self.queue.lock().unwrap().get(idx).cloned();
            let Some(track) = track else { return self.stop(discard) };
            let dec = match Stream::open(&track, &self.sink) {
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
                match AlsaOut::open(&self.device, &want, self.buffer_ms) {
                    Ok(o) => self.out = Some(o),
                    Err(e) => {
                        self.emit(Event::Error(format!("{e:#}")));
                        return self.stop(true);
                    }
                }
            }
            let o = self.out.as_ref().unwrap();
            let info = if dec.fmt().spdif {
                format!("{} bitstream (untouched) → {} {:?}", dec.codec().to_uppercase(), self.device, o.sample_format)
            } else {
                format!(
                    "{} | {} Hz | {} bit | {} ch → {} {:?}",
                    dec.codec().to_uppercase(),
                    dec.fmt().rate,
                    dec.fmt().bits,
                    dec.fmt().channels,
                    self.device,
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

    fn handle(&mut self, cmd: Cmd) {
        if let Cmd::Current(i) = cmd {
            if let Some(cur) = self.cur.as_mut() {
                cur.0 = i;
            }
            self.order.clear();
            if let Some(r) = self.remote.as_mut() {
                r.idx = i;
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
            if self.remote.is_some() {
                self.remote_stop();
            } else {
                // Drop what is queued in the device rather than letting it play out.
                self.stop(true);
            }
            self.out = None;
            let _ = done.send(());
            return;
        }
        if let Cmd::Output(o) = cmd {
            if self.remote.is_some() {
                self.remote_stop();
            } else if self.cur.is_some() {
                self.stop(true);
            }
            self.select(o);
            let name = match o {
                Out::Dlna => format!("DLNA {}", crate::config::DLNA_RENDERER),
                Out::PipeWire => "PipeWire (system output)".to_string(),
                Out::Hdmi => format!("HDMI {}", self.device),
            };
            return self.emit(Event::Output(name));
        }
        if let Cmd::ReplayGain(g) = cmd {
            self.gain_mode = g;
            let track = self.cur.as_ref().and_then(|(i, _)| self.queue.lock().unwrap().get(*i).cloned());
            if let Some(t) = track {
                (self.gain, self.gain_info) = self.replaygain(&t);
            }
            return;
        }
        if let Cmd::Shuffle(on) = cmd {
            self.shuffle = on;
            self.order.clear();
            if self.remote.is_some() {
                // The renderer already holds the old "next" track; queue the new choice.
                self.remote_queue_next();
            }
            return;
        }
        if self.dlna {
            return self.remote_handle(cmd);
        }
        match cmd {
            Cmd::Output(_) | Cmd::Shuffle(_) | Cmd::ReplayGain(_) | Cmd::Quit(_) | Cmd::Volume(_) | Cmd::Mute(_) | Cmd::Current(_) => {}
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
