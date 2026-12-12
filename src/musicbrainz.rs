//! Album tagging from MusicBrainz: search for releases, read one release's track list, match a
//! selection of tracks to it, and fetch its front cover from the Cover Art Archive.
//!
//! MusicBrainz asks for at most one request a second and a User-Agent naming the program and a
//! contact; without the contact it answers "busy" (503) to everything.

use crate::titlefmt::Fields;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const API: &str = "https://musicbrainz.org/ws/2";

/// A search result: enough to tell releases apart in a list.
#[derive(Clone, Debug, Default)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub date: String,
    pub country: String,
    /// "2×CD", "Hybrid SACD", "CD + DVD-Video"...
    pub format: String,
    /// Track count of each medium.
    pub media: Vec<usize>,
    pub label: String,
    pub catno: String,
    /// MusicBrainz's own search score (0-100).
    pub score: u32,
}

/// A release with its track list.
#[derive(Clone, Debug, Default)]
pub struct Release {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub artist_ids: Vec<String>,
    pub date: String,
    pub original_date: String,
    pub country: String,
    pub barcode: String,
    pub label: String,
    pub catno: String,
    pub group_id: String,
    pub has_front: bool,
    pub media: Vec<Medium>,
}

#[derive(Clone, Debug, Default)]
pub struct Medium {
    pub position: u32,
    pub format: String,
    pub title: String,
    pub tracks: Vec<MbTrack>,
}

#[derive(Clone, Debug, Default)]
pub struct MbTrack {
    /// The track's own id (MUSICBRAINZ_RELEASETRACKID).
    pub id: String,
    /// The recording's id (MUSICBRAINZ_TRACKID, as Picard and foobar2000 use it).
    pub recording: String,
    pub position: u32,
    pub title: String,
    pub artist: String,
    pub artist_ids: Vec<String>,
    /// Seconds (None when MusicBrainz doesn't know).
    pub length: Option<f64>,
}

impl Release {
    pub fn track_count(&self) -> usize {
        self.media.iter().map(|m| m.tracks.len()).sum()
    }

    /// "2×CD", "Hybrid SACD", "CD + DVD-Video".
    pub fn format(&self) -> String {
        format_of(self.media.iter().map(|m| m.format.as_str()))
    }
}

// ---------------------------------------------------------------------------------------
// HTTP

/// The contact sent with every request (an email address or a URL), entered in the lookup
/// window and kept in the database.
static CONTACT: Mutex<String> = Mutex::new(String::new());

/// Settings key the lookup window keeps the contact under.
pub const CONTACT_SETTING: &str = "musicbrainz.contact";

pub fn set_contact(contact: &str) {
    *CONTACT.lock().unwrap() = contact.trim().to_string();
}

fn user_agent() -> Result<String> {
    let contact = CONTACT.lock().unwrap().clone();
    if contact.is_empty() {
        bail!("MusicBrainz needs a contact (your email address) to answer: fill in Contact at the top");
    }
    Ok(format!("barfoo/{} ( {contact} )", env!("CARGO_PKG_VERSION")))
}

/// Percent-encode a query value.
fn encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// GET a URL with the system's curl (following redirects): the HTTP status and the body.
/// curl rather than a Rust HTTP client keeps a TLS stack out of the binary.
fn fetch(url: &str, ua: &str, accept: &str) -> Result<(u16, Vec<u8>)> {
    let out = std::process::Command::new("curl")
        .args(["-sS", "-L", "--max-time", "30", "--max-filesize", "67108864", "-w", "\n%{http_code}"])
        .args(["-A", ua, "-H", &format!("Accept: {accept}"), "--", url])
        .output()
        .context("could not run curl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("curl: "));
    }
    let mut body = out.stdout;
    let cut = body.iter().rposition(|&b| b == b'\n').context("curl sent no status")?;
    let status = std::str::from_utf8(&body[cut + 1..]).ok().and_then(|s| s.trim().parse().ok()).context("curl sent no status")?;
    body.truncate(cut);
    Ok((status, body))
}

/// When the last MusicBrainz request went out, to keep to one a second across threads.
static LAST: Mutex<Option<Instant>> = Mutex::new(None);

/// GET a MusicBrainz web-service URL as JSON, keeping to the rate limit and retrying while the
/// server says it is busy.
fn get(path: &str, query: &[(&str, &str)]) -> Result<Value> {
    let ua = user_agent()?;
    let mut url = format!("{API}/{path}?fmt=json");
    for (k, v) in query {
        url.push_str(&format!("&{k}={}", encode(v)));
    }
    for attempt in 0..5 {
        {
            let mut last = LAST.lock().unwrap();
            if let Some(t) = *last {
                let wait = Duration::from_millis(1100).saturating_sub(t.elapsed());
                std::thread::sleep(wait);
            }
            *last = Some(Instant::now());
        }
        let (status, body) = fetch(&url, &ua, "application/json").context("could not reach MusicBrainz")?;
        let body = String::from_utf8_lossy(&body);
        match status {
            200 => return serde_json::from_str(&body).context("MusicBrainz sent something that isn't JSON"),
            503 | 429 if attempt < 4 => std::thread::sleep(Duration::from_secs(2 << attempt)),
            404 => bail!("MusicBrainz has no such release"),
            _ => {
                let msg = serde_json::from_str::<Value>(&body).ok().and_then(|v| v["error"].as_str().map(str::to_string));
                bail!("MusicBrainz answered {status}{}", msg.map(|m| format!(": {m}")).unwrap_or_default());
            }
        }
    }
    bail!("MusicBrainz is busy; try again in a minute")
}

// ---------------------------------------------------------------------------------------
// Parsing

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// An artist credit as one string ("A feat. B"), and its artists' ids.
fn credit(v: &Value) -> (String, Vec<String>) {
    let mut name = String::new();
    let mut ids = Vec::new();
    for c in v.as_array().into_iter().flatten() {
        name.push_str(c["name"].as_str().or(c["artist"]["name"].as_str()).unwrap_or_default());
        name.push_str(c["joinphrase"].as_str().unwrap_or_default());
        if let Some(id) = c["artist"]["id"].as_str() {
            ids.push(id.to_string());
        }
    }
    (name, ids)
}

/// First label and catalogue number.
fn label_info(v: &Value) -> (String, String) {
    let infos = v.as_array().map(Vec::as_slice).unwrap_or_default();
    let label = infos.iter().find_map(|i| i["label"]["name"].as_str()).unwrap_or_default().to_string();
    let catno = infos.iter().find_map(|i| i["catalog-number"].as_str()).unwrap_or_default().to_string();
    (label, catno)
}

/// Media formats summed up: "2×CD", "Hybrid SACD", "CD + DVD-Video".
fn format_of<'a>(formats: impl Iterator<Item = &'a str>) -> String {
    let mut groups: Vec<(String, usize)> = Vec::new();
    for f in formats {
        let f = if f.is_empty() { "(unknown)" } else { f };
        match groups.last_mut() {
            Some((g, n)) if g == f => *n += 1,
            _ => groups.push((f.to_string(), 1)),
        }
    }
    groups.iter().map(|(f, n)| if *n > 1 { format!("{n}×{f}") } else { f.clone() }).collect::<Vec<_>>().join(" + ")
}

fn parse_candidate(r: &Value) -> Candidate {
    let (label, catno) = label_info(&r["label-info"]);
    let media = r["media"].as_array().map(Vec::as_slice).unwrap_or_default();
    Candidate {
        id: s(&r["id"]),
        title: s(&r["title"]),
        artist: credit(&r["artist-credit"]).0,
        date: s(&r["date"]),
        country: s(&r["country"]),
        format: format_of(media.iter().map(|m| m["format"].as_str().unwrap_or_default())),
        media: media.iter().map(|m| m["track-count"].as_u64().unwrap_or(0) as usize).collect(),
        label,
        catno,
        score: r["score"].as_u64().unwrap_or(0) as u32,
    }
}

fn parse_release(r: &Value) -> Release {
    let (artist, artist_ids) = credit(&r["artist-credit"]);
    let (label, catno) = label_info(&r["label-info"]);
    let media = r["media"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, m)| Medium {
            position: m["position"].as_u64().map(|p| p as u32).unwrap_or(i as u32 + 1),
            format: s(&m["format"]),
            title: s(&m["title"]),
            tracks: m["tracks"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(j, t)| {
                    // A track's own credit, else its recording's, else the release's.
                    let own = if t["artist-credit"].is_array() { &t["artist-credit"] } else { &t["recording"]["artist-credit"] };
                    let (a, ids) = credit(own);
                    let (a, ids) = if a.is_empty() { (artist.clone(), artist_ids.clone()) } else { (a, ids) };
                    let title = t["title"].as_str().or(t["recording"]["title"].as_str()).unwrap_or_default().to_string();
                    let ms = t["length"].as_f64().or(t["recording"]["length"].as_f64());
                    MbTrack {
                        id: s(&t["id"]),
                        recording: s(&t["recording"]["id"]),
                        position: t["position"].as_u64().map(|p| p as u32).unwrap_or(j as u32 + 1),
                        title,
                        artist: a,
                        artist_ids: ids,
                        length: ms.map(|ms| ms / 1000.0),
                    }
                })
                .collect(),
        })
        .collect();
    Release {
        id: s(&r["id"]),
        title: s(&r["title"]),
        artist,
        artist_ids,
        date: s(&r["date"]),
        original_date: s(&r["release-group"]["first-release-date"]),
        country: s(&r["country"]),
        barcode: s(&r["barcode"]),
        label,
        catno,
        group_id: s(&r["release-group"]["id"]),
        has_front: r["cover-art-archive"]["front"].as_bool().unwrap_or(false),
        media,
    }
}

// ---------------------------------------------------------------------------------------
// Queries

/// Quote a phrase for the search syntax (Lucene).
fn phrase(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Releases named `album` (by `artist`, when given). Popular albums have hundreds of
/// editions that all score the same, so those with `tracks` tracks (in all or on one medium)
/// are asked for first, then the rest follow.
pub fn search(artist: &str, album: &str, tracks: usize) -> Result<Vec<Candidate>> {
    let (artist, album) = (artist.trim(), album.trim());
    if album.is_empty() {
        bail!("Give an album title to look for");
    }
    let mut q = format!("release:{}", phrase(album));
    if !artist.is_empty() {
        q.push_str(&format!(" AND artist:{}", phrase(artist)));
    }
    let parse = |v: Value| v["releases"].as_array().into_iter().flatten().map(parse_candidate).collect::<Vec<_>>();
    let mut out = Vec::new();
    if tracks > 0 {
        let fitting = format!("{q} AND (tracks:{tracks} OR tracksmedium:{tracks})");
        out = parse(get("release/", &[("query", &fitting), ("limit", "25")])?);
    }
    for c in parse(get("release/", &[("query", &q), ("limit", "50")])?) {
        if !out.iter().any(|o| o.id == c.id) {
            out.push(c);
        }
    }
    Ok(out)
}

/// One release with its tracks.
pub fn release(id: &str) -> Result<Release> {
    let v = get(&format!("release/{id}"), &[("inc", "recordings artist-credits labels release-groups")])?;
    let r = parse_release(&v);
    if r.id.is_empty() {
        bail!("MusicBrainz sent no release");
    }
    Ok(r)
}

/// A release id in pasted text: a bare id or a musicbrainz.org/release/… link.
pub fn parse_id(text: &str) -> Option<String> {
    let text = text.trim();
    let start = text.find("/release/").map(|i| i + 9).unwrap_or(0);
    let id: String = text[start..].chars().take(36).collect();
    let ok = id.len() == 36
        && id.chars().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() });
    ok.then(|| id.to_lowercase())
}

/// The release's front cover (about 1200 pixels across where the archive has that size), with
/// its file extension. None when the archive has no front cover.
pub fn front_cover(id: &str) -> Result<Option<(Vec<u8>, &'static str)>> {
    let ua = user_agent()?;
    for size in ["front-1200", "front"] {
        let url = format!("https://coverartarchive.org/release/{id}/{size}");
        let (status, data) = fetch(&url, &ua, "image/*").context("could not reach the Cover Art Archive")?;
        match status {
            200 => {
                let ext = if data.starts_with(b"\x89PNG") {
                    "png"
                } else if data.starts_with(&[0xff, 0xd8]) {
                    "jpg"
                } else {
                    return Err(anyhow!("the cover is neither JPEG nor PNG"));
                };
                return Ok(Some((data, ext)));
            }
            404 => continue,
            st => bail!("the Cover Art Archive answered {st}"),
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------------------
// Matching

/// What is known about one of the files being tagged.
#[derive(Clone, Debug, Default)]
pub struct FileInfo {
    pub disc: Option<u32>,
    pub track: Option<u32>,
    /// Lower-case words of the title (empty when the file has none).
    pub words: Vec<String>,
    pub duration: f64,
}

/// Which release track each file gets: (medium index, track index), in file order.
#[derive(Clone, Debug, Default)]
pub struct Mapping {
    pub pairs: Vec<Option<(usize, usize)>>,
    /// 0-1: how well the lengths agree, counting unmatched files as misses.
    pub score: f64,
}

fn num(text: &str) -> Option<u32> {
    let digits: String = text.trim().chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

impl FileInfo {
    pub fn new(disc: &str, track: &str, title: &str, duration: f64) -> Self {
        FileInfo { disc: num(disc), track: num(track), words: words(title), duration }
    }
}

/// A Latin letter without its accent ("é" → "e"), so spellings with and without accents match.
fn plain(c: char) -> char {
    const GROUPS: &[(char, &str)] = &[
        ('a', "àáâãäåāăą"), ('c', "çćč"), ('d', "ď"), ('e', "èéêëēėęě"), ('i', "ìíîïīį"), ('l', "ł"), ('n', "ñńň"),
        ('o', "òóôõöøōő"), ('r', "ř"), ('s', "śšş"), ('t', "ť"), ('u', "ùúûüūůűų"), ('y', "ýÿ"), ('z', "žźż"),
    ];
    GROUPS.iter().find(|(_, from)| from.contains(c)).map(|(to, _)| *to).unwrap_or(c)
}

fn words(text: &str) -> Vec<String> {
    let folded: String = text.to_lowercase().chars().map(plain).collect();
    folded.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
}

/// How alike two titles are (0-1): the share of words they have in common, so "Fernando
/// (Spanish Version)" stays apart from "Fernando".
fn title_likeness(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let common = a.iter().filter(|w| b.contains(w)).count() as f64;
    common / a.len().max(b.len()) as f64
}

/// Files matched one by one to their likeliest tracks anywhere on the release: by title, with
/// length and track number to help (for editions with tracks the files don't have, or files
/// in another order).
fn best_matches(files: &[FileInfo], r: &Release) -> Vec<Option<(usize, usize)>> {
    let titled = files.iter().any(|f| !f.words.is_empty());
    let mut options = Vec::new();
    for (i, f) in files.iter().enumerate() {
        for (m, med) in r.media.iter().enumerate() {
            for (t, tr) in med.tracks.iter().enumerate() {
                let numbered = f.track == Some(tr.position) && f.disc.map_or(m == 0 || r.media.len() == 1, |d| d == med.position);
                let num = if numbered { 1.0 } else { 0.0 };
                let len = closeness(f.duration, tr.length);
                let score = if titled { 0.6 * title_likeness(&f.words, &words(&tr.title)) + 0.3 * len + 0.1 * num } else { 0.6 * num + 0.4 * len };
                if score >= 0.5 {
                    options.push((score, i, m, t));
                }
            }
        }
    }
    options.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut pairs = vec![None; files.len()];
    let mut used = std::collections::HashSet::new();
    for (_, i, m, t) in options {
        if pairs[i].is_none() && used.insert((m, t)) {
            pairs[i] = Some((m, t));
        }
    }
    pairs
}

/// How alike a file's length and a track's are: 1 within 3 s, falling to 0 at 15 s apart.
fn closeness(file: f64, track: Option<f64>) -> f64 {
    match track {
        None => 0.5,
        Some(l) => {
            let d = (file - l).abs();
            if d <= 3.0 { 1.0 } else { (1.0 - (d - 3.0) / 12.0).max(0.0) }
        }
    }
}

fn scored(files: &[FileInfo], r: &Release, pairs: Vec<Option<(usize, usize)>>) -> Mapping {
    let total: f64 = files
        .iter()
        .zip(&pairs)
        .map(|(f, p)| p.map(|(m, t)| closeness(f.duration, r.media[m].tracks[t].length)).unwrap_or(0.0))
        .sum();
    let score = if files.is_empty() { 0.0 } else { total / files.len() as f64 };
    Mapping { pairs, score }
}

/// Match files (in the order given) to a release's tracks:
/// - as many files as the release has tracks: in order, across all media;
/// - as many as one medium has: that medium (the one their disc number names, else the one
///   whose lengths fit best);
/// - otherwise each file to its likeliest track by title, length and number, else in order
///   from the first track.
pub fn map(files: &[FileInfo], r: &Release) -> Mapping {
    let n = files.len();
    let all: Vec<(usize, usize)> = r.media.iter().enumerate().flat_map(|(m, med)| (0..med.tracks.len()).map(move |t| (m, t))).collect();
    if n == all.len() {
        return scored(files, r, all.into_iter().map(Some).collect());
    }
    let whole: Vec<usize> = (0..r.media.len()).filter(|&m| r.media[m].tracks.len() == n).collect();
    if !whole.is_empty() {
        let disc = files.first().and_then(|f| f.disc).filter(|d| files.iter().all(|f| f.disc == Some(*d)));
        let named = disc.and_then(|d| whole.iter().copied().find(|&m| r.media[m].position == d));
        let candidates: Vec<usize> = named.map(|m| vec![m]).unwrap_or(whole);
        return candidates
            .into_iter()
            .map(|m| scored(files, r, (0..n).map(|t| Some((m, t))).collect()))
            .max_by(|a, b| a.score.total_cmp(&b.score))
            .unwrap_or_default();
    }
    if files.iter().any(|f| !f.words.is_empty() || f.track.is_some()) {
        return scored(files, r, best_matches(files, r));
    }
    scored(files, r, (0..n).map(|i| all.get(i).copied()).collect())
}

/// Could this release hold `n` files: as many tracks in all, or on one medium?
pub fn fits(c: &Candidate, n: usize) -> bool {
    c.media.iter().sum::<usize>() == n || c.media.contains(&n)
}

/// How a release ranks for `n` files: 0 the same number of tracks, 1 more (an edition with
/// extra tracks), 2 fewer; then by how many tracks it is off.
pub fn rank(c: &Candidate, n: usize) -> (u8, usize) {
    let total: usize = c.media.iter().sum();
    if fits(c, n) {
        (0, 0)
    } else if total > n {
        (1, total - n)
    } else {
        (2, n - total)
    }
}

/// The tags MusicBrainz gives one track, with foobar2000 / Picard names. `date` is the release
/// year (as the rest of the library has it); the full first-release date goes in `originaldate`.
pub fn tags(r: &Release, m: usize, t: usize) -> Fields {
    let med = &r.media[m];
    let tr = &med.tracks[t];
    let mut f = Fields::new();
    let mut put = |k: &str, v: &str| {
        if !v.is_empty() {
            f.insert(k.to_string(), v.to_string());
        }
    };
    put("title", &tr.title);
    put("artist", &tr.artist);
    put("album", &r.title);
    put("album artist", &r.artist);
    put("date", r.date.get(..4).unwrap_or(&r.date));
    put("originaldate", &r.original_date);
    put("tracknumber", &tr.position.to_string());
    put("totaltracks", &med.tracks.len().to_string());
    if r.media.len() > 1 {
        put("discnumber", &med.position.to_string());
        put("totaldiscs", &r.media.len().to_string());
        put("discsubtitle", &med.title);
    }
    put("label", &r.label);
    put("catalognumber", &r.catno);
    put("barcode", &r.barcode);
    put("releasecountry", &r.country);
    put("media", &med.format);
    put("musicbrainz_albumid", &r.id);
    put("musicbrainz_releasegroupid", &r.group_id);
    put("musicbrainz_albumartistid", &r.artist_ids.join("; "));
    put("musicbrainz_artistid", &tr.artist_ids.join("; "));
    put("musicbrainz_trackid", &tr.recording);
    put("musicbrainz_releasetrackid", &tr.id);
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(media: &[&[f64]]) -> Release {
        Release {
            media: media
                .iter()
                .enumerate()
                .map(|(i, lens)| Medium {
                    position: i as u32 + 1,
                    tracks: lens.iter().enumerate().map(|(j, l)| MbTrack { position: j as u32 + 1, length: Some(*l), ..Default::default() }).collect(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn files(lens: &[f64]) -> Vec<FileInfo> {
        lens.iter().map(|l| FileInfo { duration: *l, ..Default::default() }).collect()
    }

    #[test]
    fn whole_release() {
        let r = release(&[&[100.0, 200.0], &[300.0]]);
        let m = map(&files(&[101.0, 199.0, 300.0]), &r);
        assert_eq!(m.pairs, vec![Some((0, 0)), Some((0, 1)), Some((1, 0))]);
        assert!(m.score > 0.99);
    }

    #[test]
    fn one_medium_by_length_and_by_disc() {
        let r = release(&[&[100.0, 200.0], &[300.0, 400.0]]);
        let m = map(&files(&[300.0, 401.0]), &r);
        assert_eq!(m.pairs, vec![Some((1, 0)), Some((1, 1))]);
        let mut f = files(&[100.0, 200.0]);
        for x in &mut f {
            x.disc = Some(2);
        }
        assert_eq!(map(&f, &r).pairs, vec![Some((1, 0)), Some((1, 1))]);
    }

    #[test]
    fn by_numbers_and_partial() {
        let r = release(&[&[100.0, 200.0, 300.0]]);
        let f = vec![FileInfo { track: Some(3), duration: 300.0, ..Default::default() }, FileInfo { track: Some(9), duration: 10.0, ..Default::default() }];
        let m = map(&f, &r);
        assert_eq!(m.pairs, vec![Some((0, 2)), None]);
        assert!((m.score - 0.5).abs() < 1e-9);
    }

    /// Live check against MusicBrainz, with the contact saved by the lookup window:
    /// BARFOO_MB_TEST_DIR=<album folder> cargo test live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live() {
        let dir = std::env::var("BARFOO_MB_TEST_DIR").expect("BARFOO_MB_TEST_DIR");
        let db = rusqlite::Connection::open(crate::config::data_dir().join("barfoo.db")).unwrap();
        let contact: String = db.query_row("SELECT value FROM settings WHERE key=?1", [CONTACT_SETTING], |r| r.get(0)).expect("a contact entered in the lookup window");
        set_contact(&contact);
        let mut paths: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path().to_string_lossy().into_owned()).collect();
        paths.sort();
        let tracks: Vec<_> = paths.iter().filter_map(|p| crate::decode::probe(p).ok()).flatten().collect();
        let files: Vec<FileInfo> = tracks.iter().map(|t| FileInfo::new(&t.disc, &t.track_no, &t.title, t.duration)).collect();
        let (artist, album) = (&tracks[0].artist, &tracks[0].album);
        println!("{} files: {artist} / {album}", files.len());
        let found = search(artist, album, files.len()).unwrap();
        let mut found = found;
        found.sort_by_key(|c| rank(c, files.len()));
        println!("{} candidates, {} fit", found.len(), found.iter().filter(|c| fits(c, files.len())).count());
        for c in found.iter().take(8) {
            println!("   {:?} {} {} {} {}", c.media, c.date, c.country, c.format, c.catno);
        }
        let mut best: Option<(Release, Mapping)> = None;
        for c in found.iter().filter(|c| rank(c, files.len()).0 < 2).take(4) {
            let r = super::release(&c.id).unwrap();
            let m = map(&files, &r);
            println!("{:>4.0}%  {} {} {} {} {}", m.score * 100.0, c.date, c.country, c.format, c.catno, c.id);
            if best.as_ref().map_or(true, |b| m.score > b.1.score) {
                best = Some((r, m));
            }
        }
        let (r, m) = best.expect("a fitting release");
        for (t, p) in tracks.iter().zip(&m.pairs) {
            let Some(p) = p else {
                println!("{:>7.1}s {:<40} → (none)", t.duration, t.title);
                continue;
            };
            let f = tags(&r, p.0, p.1);
            println!("{:>7.1}s {:<40} → {} {} ({:?})", t.duration, t.title, f["tracknumber"], f["title"], r.media[p.0].tracks[p.1].length);
        }
        let cover = front_cover(&r.id).unwrap();
        println!("cover: {:?}", cover.map(|(d, e)| (d.len(), e)));
    }

    /// Writes MusicBrainz tags to a scratch copy and reads them back:
    /// BARFOO_MB_TAG_FILE=<file to overwrite> cargo test write_back -- --ignored
    #[test]
    #[ignore]
    fn write_back() {
        let path = std::env::var("BARFOO_MB_TAG_FILE").expect("BARFOO_MB_TAG_FILE");
        let mut r = release(&[&[60.0], &[61.0, 62.0]]);
        r.id = "r1".into();
        r.title = "Album".into();
        r.artist = "A & B".into();
        r.artist_ids = vec!["a1".into(), "b1".into()];
        r.date = "2001-02-03".into();
        r.original_date = "1976-10-11".into();
        r.catno = "XX-1".into();
        r.media[1].format = "Hybrid SACD".into();
        r.media[1].tracks[1].title = "Two, \"quoted\"; with semicolon".into();
        r.media[1].tracks[1].artist = "C".into();
        r.media[1].tracks[1].recording = "rec".into();
        let new = tags(&r, 1, 1);
        let cur = crate::tags::read(&path).unwrap();
        crate::tags::write(&path, &cur, &new).unwrap();
        let back = crate::tags::read(&path).unwrap();
        for (k, v) in &new {
            assert_eq!(back.get(k), Some(v), "{k}");
        }
    }

    #[test]
    fn bonus_track_edition_by_title() {
        // Ten-track album plus bonus tracks; the release has the bonus tracks in another order
        // and one the files don't have.
        let titles = ["Dancing Queen", "Fernando", "Fernando (Spanish Version)", "Happy Hawaii", "Extra"];
        let mut r = release(&[&[230.0, 254.0, 255.0, 250.0, 100.0]]);
        for (t, title) in r.media[0].tracks.iter_mut().zip(titles) {
            t.title = title.into();
        }
        let f = vec![
            FileInfo::new("", "1", "Dancing Queen", 231.0),
            FileInfo::new("", "2", "Happy Hawaii", 250.0),
            FileInfo::new("", "3", "Fernando (Spanish version)", 255.0),
            FileInfo::new("", "4", "Fernando", 254.0),
        ];
        let m = map(&f, &r);
        assert_eq!(m.pairs, vec![Some((0, 0)), Some((0, 3)), Some((0, 2)), Some((0, 1))]);
        assert!(m.score > 0.99);
        assert_eq!(rank(&Candidate { media: vec![5], ..Default::default() }, 4), (1, 1));
        assert_eq!(words("Conociéndome, conociéndote"), words("Conociendome, Conociendote"));
        assert_eq!(words("Ñandú Łódź Žižek øre"), vec!["nandu", "lodz", "zizek", "ore"]);
    }

    #[test]
    fn closeness_falls_off() {
        assert_eq!(closeness(100.0, Some(102.0)), 1.0);
        assert_eq!(closeness(100.0, Some(115.0)), 0.0);
        assert!(closeness(100.0, Some(109.0)) > 0.4);
    }

    #[test]
    fn ids_and_formats() {
        let id = "f5093c06-23e3-404f-aeaa-40f72885ee3a";
        assert_eq!(parse_id(id).as_deref(), Some(id));
        assert_eq!(parse_id(&format!("https://musicbrainz.org/release/{id}/discids")).as_deref(), Some(id));
        assert_eq!(parse_id("not an id"), None);
        assert_eq!(format_of(["CD", "CD", "DVD-Video"].into_iter()), "2×CD + DVD-Video");
        assert_eq!(phrase(r#"a "b" \c"#), r#""a \"b\" \\c""#);
        assert_eq!(encode("release:\"Kind of Blue\" AND x"), "release%3A%22Kind%20of%20Blue%22%20AND%20x");
    }

    #[test]
    fn parses_a_release() {
        let v: Value = serde_json::from_str(
            r#"{"id":"r1","title":"Album","date":"1999-03-01","country":"JP","barcode":"123",
            "artist-credit":[{"name":"A","joinphrase":" & ","artist":{"id":"a1","name":"A"}},{"name":"B","artist":{"id":"b1","name":"B"}}],
            "label-info":[{"catalog-number":"XX-1","label":{"name":"Lbl"}}],
            "release-group":{"id":"g1","first-release-date":"1959-08-17"},
            "cover-art-archive":{"front":true},
            "media":[{"position":1,"format":"Hybrid SACD","title":"","tracks":[
              {"id":"t1","position":1,"title":"One","length":61000,"recording":{"id":"rec1","title":"One"}},
              {"id":"t2","position":2,"title":"Two","length":null,"artist-credit":[{"name":"C","artist":{"id":"c1"}}],"recording":{"id":"rec2","length":5000}}]}]}"#,
        )
        .unwrap();
        let r = parse_release(&v);
        assert_eq!(r.artist, "A & B");
        assert_eq!(r.artist_ids, vec!["a1", "b1"]);
        assert!(r.has_front);
        assert_eq!(r.media[0].tracks[0].artist, "A & B");
        assert_eq!(r.media[0].tracks[1].artist, "C");
        assert_eq!(r.media[0].tracks[1].length, Some(5.0));
        let f = tags(&r, 0, 1);
        assert_eq!(f["date"], "1999");
        assert_eq!(f["originaldate"], "1959-08-17");
        assert_eq!(f["musicbrainz_trackid"], "rec2");
        assert_eq!(f["media"], "Hybrid SACD");
        assert!(!f.contains_key("discnumber"));
    }
}
