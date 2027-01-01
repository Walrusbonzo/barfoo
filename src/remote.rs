//! Remote control for the companion app: a small JSON-over-HTTP API, advertised on the local
//! network over mDNS as `_barfoo._tcp`. Calls on the player and the playlists are only parsed
//! and forwarded by the HTTP threads, and answered by whoever owns the player (the window, or
//! `Headless` when there is none). The rest (the format test, browsing, the DLNA search, ISO
//! Track Loading, reloading the settings) are answered on the HTTP thread itself.

use crate::db::Db;
use crate::dlna::Device;
use crate::engine::{Cmd, Event, Gain, Out, PhoneState, PhoneStream, Player};
use crate::formattest;
use crate::httpd::{head_line, Quality, Until, MAX_HEADERS};
use crate::profile::{Answer, Options};
use crate::track::Track;
use serde_json::{json, Value};
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const SERVICE: &str = "_barfoo._tcp.local.";

pub enum Call {
    State,
    Playlists,
    Tracks(i64),
    /// The file of a track, by its id: not told to the app, but looked into for its cover.
    File(i64),
    Create(String),
    Rename(i64, String),
    Delete(i64),
    Add(i64, Vec<PathBuf>),
    Remove(i64, Vec<i64>),
    Clear(i64),
    Play(i64, usize),
    /// Pause (true) or play on (false); without either, the one that it isn't.
    Pause(Option<bool>),
    Stop,
    Next,
    Prev,
    Seek(f64),
    /// Switch output; for the phone, which app and at what quality; for DLNA, the id of the
    /// device ("" for one known only by name), or None for the one last used.
    Output(Out, Option<(String, Quality)>, Option<String>),
    /// The phone output's app reporting on its stream.
    PhoneReport { client: String, gen: u64, position: f64, state: PhoneState },
    Shuffle(bool),
    /// ReplayGain on playback.
    Gain(Gain),
    /// Amp volume (0-100) and/or mute.
    Volume(Option<u32>, Option<bool>),
    /// Tracks matching a query, in one playlist or (None) in all of them.
    Search(String, Option<i64>),
}

/// Search results sent at most; the count still covers every match.
pub const SEARCH_SHOWN: usize = 500;

/// Collects search results as the playlists are walked.
pub struct Hits {
    query: crate::track::Query,
    count: usize,
    hits: Vec<Value>,
}

impl Hits {
    pub fn new(query: &str) -> Self {
        Hits { query: crate::track::Query::new(query), count: 0, hits: Vec::new() }
    }

    pub fn check(&mut self, playlist: i64, index: usize, t: &Track) {
        if self.query.fits(t) {
            self.count += 1;
            if self.hits.len() < SEARCH_SHOWN {
                self.hits.push(json!({ "playlist": playlist, "index": index, "track": track_json(t) }));
            }
        }
    }

    pub fn json(self) -> Value {
        json!({ "count": self.count, "hits": self.hits })
    }
}

pub type Reply = Result<Value, String>;

pub struct Request {
    pub call: Call,
    pub reply: Sender<Reply>,
}

pub fn host_name() -> String {
    if cfg!(windows) {
        return std::env::var("COMPUTERNAME").unwrap_or_else(|_| "barfoo".into());
    }
    #[cfg(target_os = "macos")]
    {
        let mut name = [0u8; 256];
        // SAFETY: there is room for as many bytes, and the last one stays 0.
        if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) } == 0 {
            let name = String::from_utf8_lossy(&name[..name.iter().position(|b| *b == 0).unwrap_or(0)]).into_owned();
            return name.strip_suffix(".local").unwrap_or(&name).to_string();
        }
    }
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_else(|_| "barfoo".into())
}

pub fn track_json(t: &Track) -> Value {
    json!({
        "id": t.id, "title": t.display_title(), "artist": t.artist, "album": t.album,
        "track": t.track_no, "year": t.year.chars().take(4).collect::<String>(),
        "duration": t.duration, "codec": t.codec.to_uppercase(), "rate": t.rate, "bits": t.bits,
        "channels": t.channels,
    })
}

/// What the app shows on its now-playing screen.
pub struct Snapshot<'a> {
    /// The playlist playing, and the track's place in it (None once taken out of it).
    pub playing: Option<(i64, Option<usize>)>,
    pub track: Option<&'a Track>,
    pub position: f64,
    pub paused: bool,
    pub info: &'a str,
    pub output: Out,
    /// The DLNA devices to choose from: ids, and the names the user knows them by.
    pub devices: Vec<(String, String)>,
    /// Id of the one the DLNA output plays on, or would.
    pub device: Option<String>,
    /// The amp's volume and mute, once known.
    pub volume: Option<(u32, bool)>,
    pub shuffle: bool,
    pub gain: Gain,
    /// Changes whenever a playlist or the list of playlists changes.
    pub rev: u64,
    pub error: &'a str,
    /// What the phone output's app should play.
    pub phone: Option<&'a PhoneStream>,
}

/// Where the count of changes to the playlists begins: later than any earlier run's, as the app reads them again only when it has changed.
pub fn first_rev() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |t| t.as_millis() as u64)
}

pub fn state_json(s: &Snapshot) -> Value {
    let state = match (s.playing, s.paused) {
        (None, _) => "stopped",
        (Some(_), true) => "paused",
        (Some(_), false) => "playing",
    };
    json!({
        "name": host_name(), "version": env!("CARGO_PKG_VERSION"), "state": state,
        "playlist": s.playing.map(|p| p.0), "index": s.playing.and_then(|p| p.1),
        "track": s.track.map(track_json), "position": s.position,
        "duration": s.track.map(|t| t.duration).unwrap_or(0.0), "info": s.info,
        "output": s.output.key(), "device": s.device,
        "devices": s.devices.iter().map(|(id, name)| json!({ "id": id, "name": name })).collect::<Vec<_>>(),
        "shuffle": s.shuffle, "gain": s.gain.key(), "rev": s.rev,
        "volume": s.volume.map(|v| v.0), "muted": s.volume.map(|v| v.1),
        "error": s.error, "testing": formattest::running(),
        "stream": s.phone.map(|p| json!({
            "client": p.client, "gen": p.gen, "port": p.port, "path": p.path, "start": p.start, "seekable": p.seekable,
            "quality": p.quality.key(),
        })),
    })
}

/// Start listening and advertising. Calls arrive on the returned channel.
pub fn start() -> Receiver<Request> {
    let (tx, rx) = channel();
    let port = crate::config::REMOTE_PORT;
    // BARFOO_LISTEN=127.0.0.1 serves only this machine (the Android app's own Player mode),
    // and then nothing is advertised.
    let listen = std::env::var("BARFOO_LISTEN").unwrap_or_else(|_| "0.0.0.0".into());
    let local = listen != "0.0.0.0";
    match TcpListener::bind((listen.as_str(), port)) {
        Ok(listener) => {
            std::thread::spawn(move || {
                // Kept alive for as long as we accept connections.
                let _mdns = (!local).then(|| advertise(port).map_err(|e| eprintln!("barfoo: mDNS advertising failed: {e}")));
                crate::httpd::accept(listener, crate::httpd::MOST_OPEN, move |conn| serve(conn, &tx));
            });
        }
        Err(e) => eprintln!("barfoo: remote control unavailable, port {port}: {e}"),
    }
    rx
}

fn advertise(port: u16) -> Result<mdns_sd::ServiceDaemon, mdns_sd::Error> {
    let name = host_name();
    let daemon = mdns_sd::ServiceDaemon::new()?;
    let props = [("version", env!("CARGO_PKG_VERSION"))];
    let info = mdns_sd::ServiceInfo::new(SERVICE, &name, &format!("{name}.local."), "", port, &props[..])?.enable_addr_auto();
    daemon.register(info)?;
    Ok(daemon)
}

/// Largest request body taken; a longer one is answered with 413.
const MAX_BODY: usize = 1 << 20;

/// How long the app may take over a request's head, and then over its body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

fn serve(conn: TcpStream, tx: &Sender<Request>) {
    answer(&conn, tx);
    crate::httpd::part(&conn);
}

fn answer(conn: &TcpStream, tx: &Sender<Request>) {
    let mut rd = BufReader::new(Until { conn, end: Instant::now() + REQUEST_TIMEOUT });
    let reply = |code: &str, out: Value| {
        let out = out.to_string();
        let mut w = conn;
        // In one write: `write!` straight to the socket sends a packet for each piece.
        let all = format!("HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
        let _ = w.write_all(all.as_bytes());
    };
    // A line longer than httpd's MAX_LINE, or more than MAX_HEADERS header lines.
    let too_large = || reply("431 Request Header Fields Too Large", json!({ "error": "request head too large" }));
    let line = match head_line(&mut rd) {
        Ok(Some(line)) => line,
        Ok(None) => return too_large(),
        Err(_) => return,
    };
    let mut parts = line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next().map(str::to_string), parts.next().map(str::to_string)) else { return };
    let mut len = 0usize;
    let mut from_page = false;
    for n in 0.. {
        let h = match head_line(&mut rd) {
            Ok(Some(h)) => h,
            Ok(None) => return too_large(),
            Err(_) => return,
        };
        if h.trim().is_empty() {
            break;
        }
        if n == MAX_HEADERS {
            return too_large();
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
            from_page |= k.eq_ignore_ascii_case("origin");
        }
    }
    // Browsers say which site a page's request comes from; the app sends no such header.
    if from_page {
        return reply("403 Forbidden", json!({ "error": "not for web pages" }));
    }
    if len > MAX_BODY {
        return reply("413 Content Too Large", json!({ "error": format!("request body over {MAX_BODY} bytes") }));
    }
    let mut body = vec![0u8; len];
    rd.get_mut().end = Instant::now() + REQUEST_TIMEOUT;
    if rd.read_exact(&mut body).is_err() {
        return;
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if let ("GET", Some(id)) = (method.as_str(), path.strip_prefix("/api/art/")) {
        let art = id.parse().map_err(|_| "bad track id".to_string()).and_then(|id| ask(Call::File(id), tx));
        return match art.map(|file| file.as_str().and_then(crate::art::of_track)) {
            Ok(Some(data)) => {
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: image/*\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len());
                let mut w = conn;
                let _ = w.write_all(head.as_bytes()).and_then(|_| w.write_all(&data));
            }
            Ok(None) => reply("404 Not Found", json!({ "error": "no cover" })),
            Err(e) => reply("400 Bad Request", json!({ "error": e })),
        };
    }
    let (code, out) = match route(&method, &path, &body, tx) {
        Ok(v) => ("200 OK", v),
        Err(e) => ("400 Bad Request", json!({ "error": e })),
    };
    reply(code, out);
}

fn route(method: &str, path: &str, body: &Value, tx: &Sender<Request>) -> Reply {
    let path = path.split('?').next().unwrap_or("");
    let seg: Vec<&str> = path.trim_matches('/').split('/').collect();
    let id = |s: &str| s.parse::<i64>().map_err(|_| "bad playlist id".to_string());
    let name = || {
        let n = body["name"].as_str().unwrap_or("").trim().to_string();
        if n.is_empty() { Err("name is required".to_string()) } else { Ok(n) }
    };
    let call = match (method, seg.as_slice()) {
        ("GET", ["api", "state"]) => Call::State,
        ("GET", ["api", "playlists"]) => Call::Playlists,
        ("POST", ["api", "playlists"]) => Call::Create(name()?),
        ("GET", ["api", "playlists", p, "tracks"]) => Call::Tracks(id(p)?),
        ("POST", ["api", "playlists", p, "rename"]) => Call::Rename(id(p)?, name()?),
        ("POST", ["api", "playlists", p, "delete"]) => Call::Delete(id(p)?),
        ("POST", ["api", "playlists", p, "clear"]) => Call::Clear(id(p)?),
        ("POST", ["api", "playlists", p, "remove"]) => {
            Call::Remove(id(p)?, body["ids"].as_array().map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default())
        }
        ("POST", ["api", "playlists", p, "add"]) => {
            let mut paths = Vec::new();
            for v in body["paths"].as_array().map(Vec::as_slice).unwrap_or_default() {
                paths.push(allowed(v.as_str().unwrap_or(""), &crate::config::library())?);
            }
            if paths.is_empty() {
                return Err("paths is required".into());
            }
            Call::Add(id(p)?, paths)
        }
        ("POST", ["api", "play"]) => Call::Play(
            body["playlist"].as_i64().ok_or("playlist is required")?,
            body["index"].as_u64().unwrap_or(0) as usize,
        ),
        // {"paused": bool}: what is wanted, so that asking twice does no harm; without it, a toggle.
        ("POST", ["api", "pause"]) => Call::Pause(body["paused"].as_bool()),
        ("POST", ["api", "stop"]) => Call::Stop,
        ("POST", ["api", "next"]) => Call::Next,
        ("POST", ["api", "prev"]) => Call::Prev,
        ("POST", ["api", "seek"]) => Call::Seek(body["position"].as_f64().ok_or("position is required")?),
        // {"output": "hdmi" | "pipewire" | "dlna"}, for DLNA with "device": id; {"dlna": bool} is taken too.
        // {"output": "phone", "client": id, "quality": "low" | "high"}: play on that app.
        ("POST", ["api", "output"]) => {
            let out = match (body["output"].as_str(), body["dlna"].as_bool()) {
                (Some(k), _) => Out::from_key(k).ok_or("output must be hdmi, pipewire, dlna or phone")?,
                (None, Some(true)) => Out::Dlna,
                (None, Some(false)) => Out::Hdmi,
                _ => return Err("output is required".into()),
            };
            let phone = match out {
                Out::Phone => {
                    let client = body["client"].as_str().unwrap_or("").trim().to_string();
                    if client.is_empty() {
                        return Err("client is required for the phone output".into());
                    }
                    let quality = body["quality"].as_str().and_then(Quality::from_key).ok_or("quality must be low or high")?;
                    Some((client, quality))
                }
                _ => None,
            };
            Call::Output(out, phone, body["device"].as_str().filter(|_| out == Out::Dlna).map(str::to_string))
        }
        // {"client": id, "gen": n, "position": seconds, "state": "playing" | "paused" | "loading" | "ended" | "error"}
        ("POST", ["api", "phone", "report"]) => Call::PhoneReport {
            client: body["client"].as_str().unwrap_or("").to_string(),
            gen: body["gen"].as_u64().ok_or("gen is required")?,
            position: body["position"].as_f64().unwrap_or(0.0),
            state: body["state"].as_str().and_then(PhoneState::from_key).ok_or("state is not one of the known ones")?,
        },
        ("POST", ["api", "gain"]) => Call::Gain(body["gain"].as_str().and_then(Gain::from_key).ok_or("gain must be off, track, album or auto")?),
        ("POST", ["api", "shuffle"]) => Call::Shuffle(body["on"].as_bool().ok_or("on is required")?),
        // {"level": 0-100} and/or {"muted": bool}: the amp's own volume (DLNA output).
        ("POST", ["api", "volume"]) => {
            let (level, muted) = (body["level"].as_u64().map(|v| v.min(100) as u32), body["muted"].as_bool());
            if level.is_none() && muted.is_none() {
                return Err("level or muted is required".into());
            }
            Call::Volume(level, muted)
        }
        // {"query": "...", "playlist": id}; without a playlist every playlist is searched.
        ("POST", ["api", "search"]) => {
            let q = body["query"].as_str().unwrap_or("").trim().to_string();
            if q.is_empty() {
                return Ok(Hits::new("").json());
            }
            Call::Search(q, body["playlist"].as_i64())
        }
        // The format test (formattest.rs) runs apart from the player.
        ("GET", ["api", "test"]) => return Ok(formattest::view().json()),
        // {"quick": bool, "fresh": bool, "device": id}; without a device, the one the settings name.
        ("POST", ["api", "test", "start"]) => {
            let on = |k: &str| body[k].as_bool().unwrap_or(false);
            let device = match body["device"].as_str().filter(|id| !id.is_empty()) {
                Some(id) => Some(listed(id)?),
                None => None,
            };
            formattest::start(Options { device, ask: true, fresh: on("fresh"), quick: on("quick") })?;
            return Ok(json!({}));
        }
        // {"question": n, "answer": "plays" | "silent" | "wrong" | "again" | "ahead" | "skip"}
        ("POST", ["api", "test", "answer"]) => {
            let answer = body["answer"].as_str().and_then(Answer::from_key).ok_or("answer is not one of the known ones")?;
            formattest::answer(body["question"].as_u64().ok_or("question is required")?, answer)?;
            return Ok(json!({}));
        }
        ("POST", ["api", "test", "stop"]) => {
            formattest::stop();
            return Ok(json!({}));
        }
        ("POST", ["api", "browse"]) => return browse(body["path"].as_str().unwrap_or(""), &crate::config::library()),
        ("POST", ["api", "dlna", "search"]) => return dlna_search(),
        ("POST", ["api", "dlna", "forget"]) => return dlna_forget(body["id"].as_str().ok_or("id is required")?),
        ("GET", ["api", "iso"]) => return Ok(iso_json()),
        ("POST", ["api", "iso"]) => return iso_set(&body),
        // The settings file changed (the Android app's Music sources): read it again. Adds and
        // playback carry on.
        ("POST", ["api", "reload"]) => {
            crate::config::reload();
            crate::vfs::drop_connections();
            return Ok(json!({}));
        }
        _ => return Err(format!("no such call: {method} {path}")),
    };
    ask(call, tx)
}

/// Has the player answer a call.
fn ask(call: Call, tx: &Sender<Request>) -> Reply {
    let (reply, answer) = channel();
    tx.send(Request { call, reply }).map_err(|_| "player has gone away".to_string())?;
    answer.recv_timeout(Duration::from_secs(10)).map_err(|_| "player did not answer".to_string())?
}

/// Search the network for DLNA renderers (a few seconds) and add them to the outputs.
fn dlna_search() -> Reply {
    let found = crate::dlna::devices().map_err(|e| format!("{e:#}"))?;
    let names: Vec<String> = found.iter().map(|r| r.name.clone()).collect();
    let mut new = 0;
    crate::config::change(|s| new = crate::dlna::merge(s, found)).map_err(|e| format!("can't save the settings: {e}"))?;
    Ok(json!({ "found": names, "new": new }))
}

/// Take a DLNA device off the outputs (until a search finds it again).
fn dlna_forget(id: &str) -> Reply {
    let forget = |s: &mut crate::config::Settings| {
        if s.dlna_devices.iter().any(|d| d.id == id && d.name == s.dlna_renderer) {
            s.dlna_renderer.clear();
        }
        s.dlna_devices.retain(|d| d.id != id);
        s.dlna_names.retain(|(d, _)| d != id);
    };
    crate::config::change(forget).map_err(|e| format!("can't save the settings: {e}"))?;
    Ok(json!({}))
}

/// ISO Track Loading: the choices, with each list in the order the window shows it.
fn iso_json() -> Value {
    let p = crate::isoformat::prefs();
    let known = crate::isoformat::known();
    json!({
        "all": p.all, "both": p.both,
        "multi": crate::isoformat::ordered(&p.multi, &known, true),
        "stereo": crate::isoformat::ordered(&p.stereo, &known, false),
        // Both lists as one, as the Android app shows them when both are loaded.
        "order": crate::isoformat::combined(&p),
    })
}

fn iso_set(body: &Value) -> Reply {
    if !body.is_object() {
        return Err("no settings given".into());
    }
    let list = |k: &str| -> Vec<String> {
        body[k].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).filter(|l| crate::isoformat::Format::parse(l).is_some()).map(str::to_string).collect()).unwrap_or_default()
    };
    let (all, both) = (body["all"].as_bool().unwrap_or(false), body["both"].as_bool().unwrap_or(false));
    if body["order"].is_array() {
        crate::isoformat::save_combined(all, both, list("order"));
    } else {
        crate::isoformat::save(crate::isoformat::Prefs { all, lossy: crate::isoformat::prefs().lossy, both, multi: list("multi"), stereo: list("stereo") });
    }
    Ok(iso_json())
}

/// The DLNA device with this id, from those found in Settings.
fn listed(id: &str) -> Result<Device, String> {
    crate::config::settings().dlna_devices.into_iter().find(|d| d.id == id).ok_or_else(|| "that DLNA device is no longer in barfoo's list".to_string())
}

/// A path that may lead to another machine, as Windows reads it: it takes both slashes, also mixed. `\\server\share`, and all
/// with the prefixes `\\?\`, `\\.\` and `\??\`.
fn network_path(path: &str) -> Option<String> {
    let path = path.replace('/', "\\");
    (path.starts_with(r"\\") || path.starts_with(r"\??\")).then_some(path)
}

/// Does the path have a part that leads up? Windows shares take both slashes.
fn climbs(path: &str) -> bool {
    path.split(['/', '\\']).any(|c| c == "..")
}

/// Resolve a path from the app, refusing anything outside the library folders.
fn allowed(path: &str, library: &[PathBuf]) -> Result<PathBuf, String> {
    let outside = || format!("{path} is outside the library");
    if crate::vfs::is_remote(path) {
        // No `..` (the share readers refuse it too), so a prefix check is enough.
        let path = path.trim_end_matches('/');
        let inside = library.iter().any(|r| {
            let r = r.to_string_lossy();
            within(path, r.trim_end_matches('/'))
        });
        return if inside && !climbs(path) { Ok(PathBuf::from(path)) } else { Err(outside()) };
    }
    // On Windows, looking at a path on another machine offers it the user's login: only for those
    // the library names.
    if let Some(path) = network_path(path).filter(|_| cfg!(windows)) {
        let names = |root: &Path| within(&path, root.to_string_lossy().replace('/', "\\").trim_end_matches('\\'));
        // A mapped drive has a network path, too.
        let named = library.iter().any(|r| names(r)) || library.iter().any(|r| r.canonicalize().is_ok_and(|r| names(&crate::vfs::plain(r))));
        if !named || climbs(&path) {
            return Err(outside());
        }
    }
    let real = Path::new(path).canonicalize().map_err(|e| format!("{path}: {e}"))?;
    // Built on the folder as the library names it, so that what the app adds has the same path as what the window adds:
    // canonical ones lead from a mapped drive to the share, and over links.
    let inside = library.iter().find_map(|root| {
        let rest = real.strip_prefix(root.canonicalize().ok()?).ok()?.to_path_buf();
        Some(if rest.as_os_str().is_empty() { root.clone() } else { root.join(rest) })
    });
    inside.ok_or_else(outside)
}

/// A share path that is `root` or inside it, ignoring ASCII case. Compares bytes: the path
/// comes from the app and can hold any characters, and slicing it at the root's length would
/// panic inside a multi-byte one.
fn within(path: &str, root: &str) -> bool {
    let (p, r) = (path.as_bytes(), root.as_bytes());
    p.eq_ignore_ascii_case(r) || (p.len() > r.len() && p[..r.len()].eq_ignore_ascii_case(r) && matches!(p[r.len()], b'/' | b'\\'))
}

/// One folder of the library: sub-folders and audio files. An empty path lists the library roots.
fn browse(path: &str, library: &[PathBuf]) -> Reply {
    let entry = |p: &Path| json!({ "name": p.file_name().unwrap_or(p.as_os_str()).to_string_lossy(), "path": p.to_string_lossy() });
    if path.is_empty() {
        // A share is listed even when it can't be reached: opening it says why.
        let shown = |r: &PathBuf| {
            let s = r.to_string_lossy();
            crate::vfs::is_remote(&s) || crate::vfs::is_dir(&s)
        };
        let roots: Vec<Value> = library.iter().filter(|r| shown(r)).map(|r| entry(r)).collect();
        return Ok(json!({ "path": "", "parent": Value::Null, "dirs": roots, "files": [] }));
    }
    let dir = allowed(path, library)?;
    let (mut dirs, mut files) = (Vec::new(), Vec::new());
    let d = dir.to_string_lossy();
    for (name, is_dir) in crate::vfs::list(&d).map_err(|e| e.to_string())? {
        let p = PathBuf::from(crate::vfs::join(&d, &name));
        if is_dir {
            dirs.push(p);
        } else if crate::scan::is_audio(&p) {
            files.push(p);
        }
    }
    dirs.sort();
    files.sort();
    // The parent of a library root is the list of roots.
    let parent = match dir.parent() {
        Some(p) if allowed(&p.to_string_lossy(), library).is_ok() => p.to_string_lossy().into_owned(),
        _ => String::new(),
    };
    Ok(json!({
        "path": dir.to_string_lossy(), "parent": parent,
        "dirs": dirs.iter().map(|p| entry(p)).collect::<Vec<_>>(),
        "files": files.iter().map(|p| entry(p)).collect::<Vec<_>>(),
    }))
}

/// The player without a window: same playlists database, driven only by the app.
struct Headless {
    db: Db,
    player: Player,
    /// Playlist whose tracks are in the engine's queue.
    loaded: i64,
    /// The track playing, as it was when it started, and its place in the queue (None once
    /// it was taken out of it).
    now: Option<Arc<Track>>,
    index: Option<usize>,
    position: f64,
    paused: bool,
    info: String,
    output: Out,
    /// The DLNA device, once chosen or found among those in the settings.
    device: Option<Device>,
    volume: Option<(u32, bool)>,
    shuffle: bool,
    gain: Gain,
    rev: u64,
    error: String,
    phone: Option<PhoneStream>,
    /// Folders and files being added.
    adding: usize,
    wake: Sender<Wake>,
}

/// What the loop of `run_headless` waits for.
enum Wake {
    Call(Request),
    /// The API stopped listening.
    NoCalls,
    Player(Event),
    Scanned(i64, Vec<Track>),
    /// An add is over.
    Added,
}

/// Pass everything from `rx` on to the loop, then `last` once its sender has gone.
fn pass_on<T: Send + 'static>(rx: Receiver<T>, wake: &Sender<Wake>, each: fn(T) -> Wake, last: Option<Wake>) {
    let wake = wake.clone();
    std::thread::spawn(move || {
        for v in rx {
            if wake.send(each(v)).is_err() {
                return;
            }
        }
        if let Some(last) = last {
            let _ = wake.send(last);
        }
    });
}

/// How often the loop looks at what doesn't wake it (the format test).
const LOOK: Duration = Duration::from_secs(5);

pub fn run_headless() -> anyhow::Result<()> {
    let db = Db::open()?;
    if db.playlists()?.is_empty() {
        db.create_playlist("Default")?;
    }
    let (wake, woken) = channel();
    // Without a window the amp is the usual target; BARFOO_OUTPUT picks another.
    let output = Out::from_env().unwrap_or(Out::Dlna);
    let mut player = Player::new(crate::config::device(), crate::config::BUFFER_MS);
    pass_on(std::mem::replace(&mut player.events, channel().1), &wake, Wake::Player, None);
    let device = crate::config::dlna_device();
    if let Some(d) = &device {
        player.send(Cmd::Renderer(d.clone()));
    }
    player.send(Cmd::Output(output));
    let gain = db.setting("ui.replaygain").and_then(|g| Gain::from_key(&g)).unwrap_or(Gain::Off);
    player.send(Cmd::ReplayGain(gain));
    let mut h = Headless {
        db, player, loaded: 0, now: None, index: None, position: 0.0, paused: false, info: String::new(), output, device, volume: None,
        shuffle: false, gain, rev: first_rev(), error: String::new(), phone: None, adding: 0, wake: wake.clone(),
    };
    pass_on(start(), &wake, Wake::Call, Some(Wake::NoCalls));
    println!("barfoo: remote control on port {} as \"{}\"", crate::config::REMOTE_PORT, host_name());
    let mut told = None;
    let mut session = Session::default();
    loop {
        // The Android app holds the device awake only while there is something to do, by this
        // line in the engine's output.
        let busy = h.busy();
        if cfg!(target_os = "android") && told.replace(busy) != Some(busy) {
            println!("barfoo: {}", if busy { "busy" } else { "idle" });
        }
        // And shows what plays to Android, for the remote's buttons and the notification.
        if cfg!(target_os = "android") && session.tell(&h.playing(), h.position, Instant::now()) {
            println!("barfoo: now {}", h.playing_json());
        }
        match woken.recv_timeout(LOOK) {
            Ok(Wake::Call(req)) => {
                let _ = req.reply.send(h.handle(req.call));
            }
            Ok(Wake::Scanned(playlist, mut tracks)) => {
                if h.db.add_or_report(playlist, &mut tracks) {
                    if h.loaded == playlist {
                        h.player.add(tracks.into_iter().map(Arc::new).collect());
                    }
                    h.rev += 1;
                }
            }
            Ok(Wake::Added) => h.adding -= 1,
            Ok(Wake::NoCalls) => anyhow::bail!("remote control could not start"),
            Err(_) => {}
            Ok(Wake::Player(ev)) => match ev {
                Event::TrackStarted(track, info) => {
                    (h.index, h.info, h.position, h.paused) = (h.player.row(track.id), info, 0.0, false);
                    h.now = Some(track);
                    h.error.clear();
                }
                Event::Position(p) => h.position = p,
                Event::Paused(p) => h.paused = p,
                Event::Stopped => (h.now, h.index, h.position, h.paused) = (None, None, 0.0, false),
                Event::Output(_) | Event::Channels(_) => {}
                Event::Volume(v, m) => h.volume = Some((v, m)),
                Event::Phone(p) => h.phone = p,
                Event::Error(e) => {
                    eprintln!("barfoo: {e}");
                    h.error = e;
                }
            },
        }
    }
}

/// What was last told of what plays: the track's id, whether it is paused, and where it was when.
#[derive(Default)]
struct Session(Option<(Option<i64>, bool, f64, Option<Instant>)>);

impl Session {
    /// Whether there is something new: another track, a pause, or a position that time alone doesn't explain.
    fn tell(&mut self, (track, paused): &(Option<i64>, bool), position: f64, now: Instant) -> bool {
        let same = self.0.is_some_and(|(t, p, at, when)| {
            let went = when.map_or(0.0, |w| if p { 0.0 } else { now.duration_since(w).as_secs_f64() });
            t == *track && p == *paused && (track.is_none() || (at + went - position).abs() < 2.0)
        });
        if !same {
            self.0 = Some((*track, *paused, position, Some(now)));
        }
        !same
    }
}

/// A position in a track of `length` seconds; 0 where that isn't known.
pub(crate) fn inside(position: f64, length: f64) -> f64 {
    let p = position.max(0.0);
    if length > 0.0 { p.min(length) } else { p }
}

impl Headless {
    fn playing(&self) -> (Option<i64>, bool) {
        (self.now.as_ref().map(|t| t.id), self.paused)
    }

    fn playing_json(&self) -> Value {
        match &self.now {
            Some(t) => json!({
                "track": track_json(t), "paused": self.paused, "position": self.position, "playlist": self.loaded, "index": self.index,
            }),
            None => json!({}),
        }
    }

    /// Is there anything to do without being asked: playing (paused on a renderer too, which
    /// can carry on by itself from its own remote), adding, or testing formats?
    fn busy(&self) -> bool {
        (self.now.is_some() && (!self.paused || self.output == Out::Dlna)) || self.adding > 0 || formattest::running()
    }

    fn devices(&self) -> Vec<(String, String)> {
        let listed = crate::config::settings().dlna_devices;
        // One asked for by name without a search.
        if self.device.is_none() {
            let named = crate::config::dlna_renderer();
            let own = (String::new(), if named.is_empty() { "DLNA".to_string() } else { named });
            return std::iter::once(own).chain(listed.iter().map(|d| (d.id.clone(), d.label()))).collect();
        }
        listed.iter().map(|d| (d.id.clone(), d.label())).collect()
    }

    fn tracks(&self) -> Result<Vec<Arc<Track>>, String> {
        Ok(self.db.tracks(self.loaded).map_err(|e| e.to_string())?.into_iter().map(Arc::new).collect())
    }

    /// Read the loaded playlist into the queue again after it changed; the track playing
    /// carries on (`Player::requeue`).
    fn reload_queue(&mut self) -> Result<(), String> {
        self.player.requeue(self.tracks()?);
        self.index = self.now.as_ref().and_then(|t| self.player.row(t.id));
        Ok(())
    }

    fn handle(&mut self, call: Call) -> Reply {
        let e = |e: anyhow::Error| e.to_string();
        let ok = Ok(json!({}));
        match call {
            Call::State => {
                return Ok(state_json(&Snapshot {
                    playing: self.now.as_ref().map(|_| (self.loaded, self.index)),
                    track: self.now.as_deref(),
                    position: self.position,
                    paused: self.paused,
                    info: &self.info,
                    output: self.output,
                    devices: self.devices(),
                    device: Some(self.device.as_ref().map(|d| d.id.clone()).unwrap_or_default()),
                    volume: self.volume,
                    shuffle: self.shuffle,
                    gain: self.gain,
                    rev: self.rev,
                    error: &self.error,
                    phone: self.phone.as_ref(),
                }));
            }
            Call::Playlists => {
                let lists = self.db.playlists().map_err(e)?;
                return Ok(lists.iter().map(|(id, name)| json!({ "id": id, "name": name })).collect());
            }
            Call::Tracks(id) => return Ok(self.db.tracks(id).map_err(e)?.iter().map(track_json).collect()),
            Call::File(id) => return Ok(self.db.path_of(id).map_or(Value::Null, Value::from)),
            Call::Create(name) => {
                let id = self.db.create_playlist(&name).map_err(e)?;
                self.rev += 1;
                return Ok(json!({ "id": id }));
            }
            Call::Rename(id, name) => self.db.rename_playlist(id, &name).map_err(e)?,
            Call::Delete(id) => {
                if self.loaded == id {
                    self.player.send(Cmd::Stop);
                    self.loaded = 0;
                }
                self.db.delete_playlist(id).map_err(e)?;
                if self.db.playlists().map_err(e)?.is_empty() {
                    self.db.create_playlist("Default").map_err(e)?;
                }
            }
            Call::Add(id, paths) => {
                let (tx, rx) = channel();
                crate::scan::spawn(paths, id, tx, None);
                self.adding += 1;
                pass_on(rx, &self.wake, |(id, tracks)| Wake::Scanned(id, tracks), Some(Wake::Added));
                return ok;
            }
            Call::Remove(id, ids) => {
                self.db.remove_tracks(&ids).map_err(e)?;
                if self.loaded == id {
                    self.reload_queue()?;
                }
            }
            Call::Clear(id) => {
                self.db.clear_playlist(id).map_err(e)?;
                if self.loaded == id {
                    self.reload_queue()?;
                }
            }
            Call::Play(id, index) => {
                self.loaded = id;
                let tracks = self.tracks()?;
                self.error.clear();
                self.player.play(tracks, index);
                // Until it starts the one before is shown, which may be in another playlist.
                self.index = self.now.as_ref().and_then(|t| self.player.row(t.id));
                return ok;
            }
            Call::Pause(want) => return { self.player.send(want.map_or(Cmd::TogglePause, Cmd::Pause)); ok },
            Call::Stop => return { self.player.send(Cmd::Stop); ok },
            Call::Next => return { self.player.send(Cmd::Next); ok },
            Call::Prev => return { self.player.send(Cmd::Prev); ok },
            Call::Seek(p) => return { self.player.send(Cmd::Seek(self.playing().0.unwrap_or(0), inside(p, self.now.as_ref().map_or(0.0, |t| t.duration)))); ok },
            Call::Output(o, phone, device) => {
                let device = device.filter(|id| !id.is_empty()).map(|id| listed(&id)).transpose()?;
                let moved = device.is_some() && device.as_ref().map(|d| &d.id) != self.device.as_ref().map(|d| &d.id);
                if let Some(d) = device {
                    self.player.send(Cmd::Renderer(d.clone()));
                    self.device = Some(d);
                }
                if let Some((client, quality)) = phone {
                    self.player.send(Cmd::PhoneTarget { client, quality });
                }
                if o != self.output || moved {
                    self.output = o;
                    self.player.send(Cmd::Output(o));
                }
                return ok;
            }
            Call::PhoneReport { client, gen, position, state } => {
                self.player.send(Cmd::PhoneReport { client, gen, position, state });
                return ok;
            }
            Call::Gain(g) => {
                self.gain = g;
                self.player.send(Cmd::ReplayGain(g));
                self.db.set_setting("ui.replaygain", g.key());
                return ok;
            }
            Call::Shuffle(on) => {
                self.shuffle = on;
                self.player.send(Cmd::Shuffle(on));
                return ok;
            }
            Call::Volume(level, muted) => {
                if let Some(v) = level {
                    self.player.send(Cmd::Volume(v));
                }
                if let Some(m) = muted {
                    self.player.send(Cmd::Mute(m));
                }
                return ok;
            }
            Call::Search(query, only) => {
                let mut hits = Hits::new(&query);
                for (id, _) in self.db.playlists().map_err(e)? {
                    if only.is_some_and(|o| o != id) {
                        continue;
                    }
                    for (i, t) in self.db.tracks(id).map_err(e)?.iter().enumerate() {
                        hits.check(id, i, t);
                    }
                }
                return Ok(hits.json());
            }
        }
        self.rev += 1;
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_roots() {
        // In each pair the root's length falls inside a multi-byte character of the path.
        for (path, root) in [("smb://nas/music/宇多田ヒカル", "smb://nas/classical/Bach"), ("smb://nas/muéé", "smb://nas/music")] {
            assert!(!path.is_char_boundary(root.len()));
            assert!(!within(path, root), "{path} in {root}");
        }
        assert!(within("smb://nas/music/宇多田ヒカル", "smb://nas/music"));
        assert!(within("SMB://NAS/Music", "smb://nas/music"));
        assert!(!within("smb://nas/musicals", "smb://nas/music"));
        assert!(!within("smb://nas", "smb://nas/music"));
        assert!(within(r"\\nas\music\a", r"\\nas\music") && within(r"\\NAS\music", r"\\nas\music"));
        assert!(!within(r"\\nas\musicals", r"\\nas\music"));
    }

    /// Whatever way the library names its folder, what is in it is found by the paths that were given out, which begin with that name.
    #[test]
    fn folders_open_by_the_names_given_out() {
        let dir = crate::testing::Folder::new("browse");
        let real = dir.join("Music");
        std::fs::create_dir_all(real.join("Album").join("CD 1")).unwrap();
        std::fs::create_dir_all(dir.join("Musicals")).unwrap();
        std::fs::write(real.join("Album").join("CD 1").join("1.flac"), b"").unwrap();
        let mut roots = vec![real.clone()];
        // A link stands for a mapped drive, whose canonical path is another one, too.
        let link = dir.join("Link");
        #[cfg(windows)]
        let _ = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).args([&link, &real]).output();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        if link.is_dir() {
            roots.push(link.clone());
        }
        // The same folder as on a share: other machines may not have this one.
        let shared = PathBuf::from(real.to_string_lossy().replacen(':', "$", 1)).to_string_lossy().into_owned();
        let shared = PathBuf::from(format!(r"\\localhost\{shared}"));
        if cfg!(windows) && shared.is_dir() {
            roots.push(shared);
        }
        for root in &roots {
            let library = [root.clone()];
            let open = |path: &str| browse(path, &library).unwrap();
            let first = |v: &Value, what: &str| v[what][0]["path"].as_str().unwrap_or_else(|| panic!("no {what} in {v}")).to_string();
            let top = first(&open(""), "dirs");
            let album = open(&first(&open(&top), "dirs"));
            assert_eq!((album["path"].as_str(), album["parent"].as_str()), (root.join("Album").to_str(), root.to_str()));
            let cd = open(&first(&album, "dirs"));
            assert_eq!(first(&cd, "files"), root.join("Album").join("CD 1").join("1.flac").to_string_lossy());
            assert_eq!(open(&top)["parent"], "");
            let up = root.join("Album").join("..").join("..").join("Musicals");
            for outside in [dir.join("Musicals"), dir.to_path_buf(), up, root.with_file_name("Musicals")] {
                assert!(browse(&outside.to_string_lossy(), &library).unwrap_err().ends_with("is outside the library"));
            }
        }
        if link.is_dir() {
            let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
        }
    }

    #[test]
    fn climbing_out_of_a_share() {
        for path in ["smb://nas/music/a/../../b", r"smb://nas/music/a\..\..\b", r"smb://nas/music\..\b", ".."] {
            assert!(climbs(path), "{path}");
        }
        for path in ["smb://nas/music/a", "smb://nas/music/..a/b..", r"\\nas\music\...\a", ""] {
            assert!(!climbs(path), "{path}");
        }
    }

    /// Windows offers its login to the machine that a path names: which ones do must be known without looking at them.
    #[test]
    fn paths_to_other_machines() {
        for path in [r"\\h\s", "//h/s", r"\/h/s", r"/\h/s", r"\??\UNC\h\s", r"\\?\UNC\h\s", r"//?/UNC/h/s", r"\\.\UNC\h\s", r"/??/UNC/h/s"] {
            assert!(network_path(path).is_some(), "{path}");
        }
        for path in [r"C:\Music", "Z:/Music", "/home/music", r"\Music", "Music", ""] {
            assert!(network_path(path).is_none(), "{path}");
        }
    }

    #[test]
    fn seeks_stay_in_the_track() {
        assert_eq!([(-30.0, 100.0), (5.0, 100.0), (1e9, 100.0), (-1.0, 0.0), (50.0, 0.0)].map(|(p, length)| inside(p, length)), [0.0, 5.0, 100.0, 0.0, 50.0]);
    }

    #[test]
    fn search_hits() {
        let t = |artist: &str, title: &str| Track { artist: artist.into(), title: title.into(), ..Default::default() };
        let mut hits = Hits::new("floyd");
        for (i, tr) in [t("Pink Floyd", "Time"), t("Led Zeppelin", "Time"), t("Pink Floyd", "Money")].iter().enumerate() {
            hits.check(7, i, tr);
        }
        for i in 0..SEARCH_SHOWN + 5 {
            hits.check(8, i, &t("Pink Floyd", "Echoes"));
        }
        let v = hits.json();
        assert_eq!(v["count"], SEARCH_SHOWN + 7);
        assert_eq!(v["hits"].as_array().unwrap().len(), SEARCH_SHOWN);
        assert_eq!((v["hits"][1]["playlist"].as_i64(), v["hits"][1]["index"].as_u64()), (Some(7), Some(2)));
        assert_eq!(v["hits"][0]["track"]["title"], "Time");
    }

    #[test]
    fn told_only_what_is_new() {
        let t = Instant::now();
        let after = |s: f64| t + Duration::from_secs_f64(s);
        let mut s = Session::default();
        assert!(s.tell(&(None, false), 0.0, t) && !s.tell(&(None, false), 0.0, after(9.0)));
        assert!(s.tell(&(Some(1), false), 0.0, t));
        // It plays on, a little late.
        assert!(!s.tell(&(Some(1), false), 9.5, after(10.0)));
        assert!(s.tell(&(Some(1), true), 9.5, after(10.0)) && !s.tell(&(Some(1), true), 9.5, after(60.0)));
        // Sought.
        assert!(s.tell(&(Some(1), false), 9.5, after(60.0)) && s.tell(&(Some(1), false), 100.0, after(61.0)));
        assert!(!s.tell(&(Some(1), false), 101.0, after(62.0)) && s.tell(&(Some(2), false), 101.0, after(62.0)));
    }

    /// Twice the same pause is asked for as that, not as two toggles.
    #[test]
    fn pause_says_what_is_wanted() {
        let (tx, calls) = channel::<Request>();
        let player = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for r in calls {
                let Call::Pause(want) = r.call else { panic!("another call") };
                seen.push(want);
                r.reply.send(Ok(json!({}))).unwrap();
            }
            seen
        });
        for body in [json!({ "paused": true }), json!({ "paused": true }), json!({ "paused": false }), json!({}), Value::Null] {
            route("POST", "/api/pause", &body, &tx).unwrap();
        }
        drop(tx);
        assert_eq!(player.join().unwrap(), [Some(true), Some(true), Some(false), None, None]);
    }

    /// `serve` answering `request` over a socket on 127.0.0.1, with no player behind it.
    fn exchange(request: &[u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let conn = listener.accept().unwrap().0;
        std::thread::spawn(move || {
            let (tx, player) = channel();
            drop(player);
            serve(conn, &tx);
        });
        let _ = client.write_all(request);
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reply = Vec::new();
        let _ = client.read_to_end(&mut reply);
        String::from_utf8_lossy(&reply).into_owned()
    }

    #[test]
    fn request_heads_over_the_limits_get_431() {
        let long = "a".repeat(crate::httpd::MAX_LINE);
        for request in [
            format!("POST /api/stop HTTP/1.1\r\nX-Long: {long}\r\n\r\n"),
            format!("POST /api/{long} HTTP/1.1\r\n\r\n"),
            format!("POST /api/stop HTTP/1.1\r\n{}\r\n", "X-A: b\r\n".repeat(MAX_HEADERS + 1)),
        ] {
            let reply = exchange(request.as_bytes());
            assert!(reply.starts_with("HTTP/1.1 431 "), "{reply}");
        }
        // Within them, the call is made (and finds no player).
        let at = format!("POST /api/stop HTTP/1.1\r\nX-Long: {}\r\n{}\r\n", &long[10..], "X-A: b\r\n".repeat(MAX_HEADERS - 1));
        let reply = exchange(at.as_bytes());
        assert!(reply.starts_with("HTTP/1.1 400 ") && reply.contains("player has gone away"), "{reply}");
    }

    #[test]
    fn bodies_over_the_limit_get_413() {
        let reply = exchange(format!("POST /api/stop HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1).as_bytes());
        assert!(reply.starts_with("HTTP/1.1 413 "), "{reply}");
        // A body within it is read and the call made: a seek with its position gets as far as
        // the player.
        let body = r#"{"position": 1.5}"#;
        let reply = exchange(format!("POST /api/seek HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
        assert!(reply.starts_with("HTTP/1.1 400 ") && reply.contains("player has gone away"), "{reply}");
    }
}
