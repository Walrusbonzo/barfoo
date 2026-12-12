//! Tags and ReplayGain for SACD and DVD-Audio disc images, kept in an XML file beside the
//! image ("Album.iso" → "Album.xml"). The format is the "SACD metabase" of the foobar2000 SACD
//! plugin (foo_input_sacd), so files it wrote are read and kept, and files written here open
//! there:
//!
//! ```text
//! <?xml version="1.0" encoding="utf-8"?><!--SACD metabase file--><root>
//!   <store id="<MD5 of master TOC sectors 510-519, upper-case hex>" type="SACD" version="1.1">
//!     <track id="2"><meta name="TITLE" value="…"/><replaygain name="replaygain_track_gain" value="+1.15 dB"/></track>
//! ```
//!
//! SACD track ids number the stereo area's tracks first, then the multichannel area's. Several
//! values in one field are separated by ';'. Anything else in the file (album art, unknown
//! elements) is kept as it is.
//!
//! DVD-Audio has no such reference format: barfoo uses the same layout with type "DVDA", the
//! MD5 of AUDIO_TS.IFO as the store id and its own track numbering (titleset·10000 +
//! title·100 + track) as track ids.

use crate::titlefmt::Fields;
use crate::track::Track;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Sacd,
    Dvda,
}

impl Kind {
    fn type_name(self) -> &'static str {
        match self {
            Kind::Sacd => "SACD",
            Kind::Dvda => "DVDA",
        }
    }
    fn comment(self) -> &'static str {
        match self {
            Kind::Sacd => "SACD metabase file",
            Kind::Dvda => "DVD-Audio metabase file",
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    /// "meta" or "replaygain".
    tag: String,
    name: String,
    value: String,
}

#[derive(Clone, Debug)]
enum Item {
    Track { id: String, entries: Vec<Entry>, extra: Vec<String> },
    /// Any other element (album art...), as it was in the file.
    Raw(String),
}

/// One disc image's XML, loaded.
pub struct Metabase {
    path: PathBuf,
    kind: Kind,
    store_id: String,
    version: String,
    items: Vec<Item>,
    /// SACD: tracks in the stereo and multichannel areas (0 when the area is missing).
    areas: (u32, u32),
}

/// Is this a disc-image track whose tags live in a metabase?
pub fn handles(t: &Track) -> bool {
    t.subtrack != 0 && t.path.to_lowercase().ends_with(".iso")
}

pub fn xml_path(iso: &str) -> PathBuf {
    Path::new(iso).with_extension("xml")
}

fn hex_md5(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    Md5::digest(data).iter().map(|b| format!("{b:02X}")).collect()
}

fn unescape_value(v: &str) -> String {
    v.to_string()
}

fn escape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            c => out.push(c),
        }
    }
    out
}

impl Metabase {
    /// Load (or start) the metabase of an image. Fails when the image is neither an SACD
    /// nor a DVD-Audio disc, or when the XML beside it belongs to another disc.
    pub fn open(iso: &str) -> Result<Self> {
        let (kind, store_id, areas) = if let Ok(mut img) = crate::sacd::Image::open(iso) {
            let toc = img.master_toc()?;
            let disc = img.disc()?;
            let count = |a: &Option<crate::sacd::Area>| a.as_ref().map(|a| a.tracks.len() as u32).unwrap_or(0);
            (Kind::Sacd, hex_md5(&toc), (count(&disc.stereo), count(&disc.multi)))
        } else {
            (Kind::Dvda, hex_md5(&crate::dvda::audio_ts_ifo(iso)?), (0, 0))
        };
        let path = xml_path(iso);
        let mut mb = Metabase { path: path.clone(), kind, store_id, version: "1.2".into(), items: Vec::new(), areas };
        let Ok(text) = std::fs::read_to_string(&path) else { return Ok(mb) };
        let doc = roxmltree::Document::parse(&text).with_context(|| format!("read {}", path.display()))?;
        let Some(store) = doc.root_element().children().find(|n| n.has_tag_name("store")) else { return Ok(mb) };
        let (id, ty) = (store.attribute("id").unwrap_or(""), store.attribute("type").unwrap_or(""));
        if !id.eq_ignore_ascii_case(&mb.store_id) || ty != kind.type_name() {
            bail!("{} belongs to another disc (store id {id}, this disc is {})", path.display(), mb.store_id);
        }
        if let Some(v) = store.attribute("version") {
            mb.version = v.to_string();
        }
        for node in store.children().filter(|n| n.is_element()) {
            if node.has_tag_name("track") {
                let mut entries = Vec::new();
                let mut extra = Vec::new();
                for e in node.children().filter(|n| n.is_element()) {
                    match (e.attribute("name"), e.attribute("value")) {
                        (Some(n), Some(v)) if e.has_tag_name("meta") || e.has_tag_name("replaygain") => entries.push(Entry {
                            tag: e.tag_name().name().to_string(),
                            name: n.to_string(),
                            value: unescape_value(v),
                        }),
                        _ => extra.push(text[e.range()].to_string()),
                    }
                }
                mb.items.push(Item::Track { id: node.attribute("id").unwrap_or("").to_string(), entries, extra });
            } else {
                mb.items.push(Item::Raw(text[node.range()].to_string()));
            }
        }
        Ok(mb)
    }

    /// The XML track id of a barfoo disc track.
    fn track_id(&self, subtrack: u32) -> u32 {
        match self.kind {
            Kind::Sacd if subtrack > 1000 => (subtrack - 1000) + self.areas.0,
            _ => subtrack,
        }
    }

    /// The same track in the other area, when both areas hold the same tracks (the plugin's
    /// "linked tags": titles typed for the stereo track show on the multichannel one too).
    fn linked_id(&self, id: u32) -> Option<u32> {
        let (st, mc) = self.areas;
        (self.kind == Kind::Sacd && st > 0 && st == mc).then(|| if id <= st { id + st } else { id - st })
    }

    fn entries(&self, id: u32) -> Option<&Vec<Entry>> {
        let id = id.to_string();
        self.items.iter().find_map(|i| match i {
            Item::Track { id: tid, entries, .. } if *tid == id => Some(entries),
            _ => None,
        })
    }

    fn entries_mut(&mut self, id: u32) -> &mut Vec<Entry> {
        let key = id.to_string();
        let at = self.items.iter().position(|i| matches!(i, Item::Track { id, .. } if *id == key));
        let at = at.unwrap_or_else(|| {
            self.items.push(Item::Track { id: key.clone(), entries: Vec::new(), extra: Vec::new() });
            self.items.len() - 1
        });
        match &mut self.items[at] {
            Item::Track { entries, .. } => entries,
            Item::Raw(_) => unreachable!(),
        }
    }

    /// A track's fields, with foobar2000 names ("album artist", "replaygain_track_gain"...).
    pub fn fields(&self, subtrack: u32) -> Fields {
        let mut f = Fields::new();
        for e in self.entries(self.track_id(subtrack)).into_iter().flatten() {
            let name = field_name(&e.name);
            let value = if e.tag == "meta" {
                e.value.split(';').map(str::trim).filter(|v| !v.is_empty()).collect::<Vec<_>>().join("; ")
            } else {
                e.value.trim().to_string()
            };
            if !value.is_empty() {
                f.insert(name, value);
            }
        }
        f
    }

    /// Apply changes (an empty value removes the field) to a track.
    pub fn set(&mut self, subtrack: u32, changes: &Fields) {
        let id = self.track_id(subtrack);
        let linked = self.linked_id(id);
        for (field, value) in changes {
            let rg = field.starts_with("replaygain_");
            let targets: Vec<u32> = if rg { vec![id] } else { std::iter::once(id).chain(linked).collect() };
            for target in targets {
                let entries = self.entries_mut(target);
                // Keep the spelling already in the file ("performer"), else upper case.
                let existing = entries.iter().find(|e| field_name(&e.name) == *field).map(|e| e.name.clone());
                entries.retain(|e| field_name(&e.name) != *field);
                if value.trim().is_empty() {
                    continue;
                }
                let (tag, name, value) = if rg {
                    ("replaygain", field.clone(), value.trim().to_string())
                } else {
                    let joined = value.split(';').map(str::trim).filter(|v| !v.is_empty()).collect::<Vec<_>>().join(";");
                    ("meta", existing.unwrap_or_else(|| meta_name(field)), joined)
                };
                entries.push(Entry { tag: tag.into(), name, value });
            }
        }
        // A track left with nothing goes, as in the plugin.
        self.items.retain(|i| !matches!(i, Item::Track { entries, extra, .. } if entries.is_empty() && extra.is_empty()));
    }

    pub fn save(&self) -> Result<()> {
        let mut x = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><!--{}--><root><store id=\"{}\" type=\"{}\" version=\"{}\">",
            self.kind.comment(),
            self.store_id,
            self.kind.type_name(),
            escape(&self.version)
        );
        for item in &self.items {
            match item {
                Item::Raw(raw) => x.push_str(raw),
                Item::Track { id, entries, extra } => {
                    x.push_str(&format!("<track id=\"{}\">", escape(id)));
                    // Tags first, then ReplayGain, as the plugin writes them.
                    for e in entries.iter().filter(|e| e.tag == "meta").chain(entries.iter().filter(|e| e.tag != "meta")) {
                        x.push_str(&format!("<{} name=\"{}\" value=\"{}\"/>", e.tag, escape(&e.name), escape(&e.value)));
                    }
                    for raw in extra {
                        x.push_str(raw);
                    }
                    x.push_str("</track>");
                }
            }
        }
        x.push_str("</store></root>");
        // Written beside the original and swapped in, so a failed write can't lose it.
        let tmp = self.path.with_extension("xml.barfoo-tmp");
        std::fs::write(&tmp, x).with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path).with_context(|| format!("replace {}", self.path.display()))?;
        Ok(())
    }
}

/// foobar2000 field name of a metabase tag name.
fn field_name(name: &str) -> String {
    let n = name.to_lowercase();
    match n.as_str() {
        "albumartist" | "album_artist" => "album artist".into(),
        "year" => "date".into(),
        "tracktotal" => "totaltracks".into(),
        "disctotal" => "totaldiscs".into(),
        _ => n,
    }
}

/// The name a field is written under (foobar2000 writes tag names in upper case).
fn meta_name(field: &str) -> String {
    field.to_uppercase()
}

/// What the disc itself says about a track (its text, track number and count): where a
/// track's tags start before anything is edited.
fn disc_fields(t: &Track) -> Fields {
    let mut f = Fields::new();
    let Ok(tracks) = crate::decode::probe_disc(&t.path) else { return f };
    let total = tracks.len();
    let Some(d) = tracks.iter().find(|d| d.subtrack == t.subtrack) else { return f };
    // "Track 3" / "Title 1.2 Track 3" are barfoo's stand-ins for a disc without text, not titles.
    let placeholder = d.title == format!("Track {}", d.track_no) || (d.title.starts_with("Title ") && d.title.contains(" Track "));
    for (k, v) in [("title", &d.title), ("artist", &d.artist), ("album", &d.album), ("date", &d.year), ("tracknumber", &d.track_no)] {
        if k == "title" && placeholder {
            continue;
        }
        if !v.is_empty() {
            f.insert(k.into(), v.clone());
        }
    }
    if !d.artist.is_empty() && crate::sacd::Image::open(&t.path).is_ok() {
        f.insert("performer".into(), d.artist.clone());
    }
    f.insert("totaltracks".into(), total.to_string());
    f
}

/// A disc track's fields: the disc's own values, with the XML's on top.
pub fn read(t: &Track) -> Result<Fields> {
    let mb = Metabase::open(&t.path)?;
    let mut f = disc_fields(t);
    f.extend(mb.fields(t.subtrack));
    Ok(f)
}

pub fn write(t: &Track, changes: &Fields) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let mut mb = Metabase::open(&t.path)?;
    // A track's first edit stores everything the disc says too, so the XML is complete (as
    // foobar2000's plugin writes it); later edits change only what was edited.
    let id = mb.track_id(t.subtrack);
    let mut all = if mb.entries(id).is_none() { disc_fields(t) } else { Fields::new() };
    all.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
    mb.set(t.subtrack, &all);
    mb.save()
}

/// Put what the XML says over what the disc says, for the playlist columns.
pub fn overlay(path: &str, tracks: &mut [Track]) {
    if !xml_path(path).exists() {
        return;
    }
    let Ok(mb) = Metabase::open(path) else { return };
    for t in tracks.iter_mut() {
        let f = mb.fields(t.subtrack);
        let get = |k: &str| f.get(k).cloned();
        if let Some(v) = get("title") {
            t.title = v;
        }
        if let Some(v) = get("artist").or_else(|| get("album artist")) {
            t.artist = v;
        }
        if let Some(v) = get("album") {
            t.album = v;
        }
        if let Some(v) = get("tracknumber") {
            t.track_no = v;
        }
        if let Some(v) = get("date") {
            t.year = v;
        }
        if let Some(v) = get("discnumber") {
            t.disc = v;
        }
        if let Some(v) = get("album artist") {
            t.album_artist = v;
        }
        for (field, slot) in [
            ("genre", &mut t.genre),
            ("composer", &mut t.composer),
            ("comment", &mut t.comment),
            ("replaygain_track_gain", &mut t.track_gain),
            ("replaygain_track_peak", &mut t.track_peak),
            ("replaygain_album_gain", &mut t.album_gain),
            ("replaygain_album_peak", &mut t.album_peak),
        ] {
            if let Some(v) = get(field) {
                *slot = v;
            }
        }
    }
}
