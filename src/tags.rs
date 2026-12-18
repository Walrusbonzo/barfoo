//! Reading and writing tags, with foobar2000's field names (`artist`, `album artist`,
//! `tracknumber`, `totaltracks`, ...) as the common vocabulary. FLAC is edited in place with
//! metaflac; MP3, MP4/M4A, WavPack and Ogg/Opus are rewritten by FFmpeg with the audio copied
//! untouched.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use crate::titlefmt::Fields;
use crate::track::Track;
use anyhow::{bail, Context, Result};
use std::path::Path;

/// Shown in the Properties dialog in this order, even when empty (as foobar2000 does).
pub const STANDARD: &[(&str, &str)] = &[
    ("Artist Name", "artist"),
    ("Track Title", "title"),
    ("Album Title", "album"),
    ("Date", "date"),
    ("Genre", "genre"),
    ("Composer", "composer"),
    ("Performer", "performer"),
    ("Album Artist", "album artist"),
    ("Track Number", "tracknumber"),
    ("Total Tracks", "totaltracks"),
    ("Disc Number", "discnumber"),
    ("Total Discs", "totaldiscs"),
    ("Comment", "comment"),
];

/// Container bookkeeping that FFmpeg reports as tags but nobody edits.
const NOT_TAGS: &[&str] = &[
    "encoder", "major_brand", "minor_version", "compatible_brands", "handler_name", "vendor_id", "creation_time",
    "duration", "vendor", "itunsmpb", "itunnorm", "itunes_cddb_1", "waveformatextensible_channel_mask", "language",
    "tlen",
];

/// The foobar2000 field name for a tag key as FFmpeg reports it.
fn field_name(key: &str) -> String {
    let k = key.to_lowercase();
    match k.as_str() {
        "album_artist" | "albumartist" | "album artist" => "album artist",
        "year" => "date",
        "track" => "tracknumber",
        "tracktotal" | "totaltracks" => "totaltracks",
        "disc" => "discnumber",
        "disctotal" | "totaldiscs" => "totaldiscs",
        _ => return k,
    }
    .to_string()
}

/// Can this track's tags be edited? Files of the formats below, and SACD / DVD-Audio image
/// tracks (whose tags go into the XML beside the image).
pub fn taggable(t: &Track) -> bool {
    writable(t) || crate::metabase::handles(t)
}

/// A track's tags: from the file, or for a disc-image track from its metabase XML.
pub fn read_t(t: &Track) -> Result<Fields> {
    if crate::metabase::handles(t) {
        crate::metabase::read(t)
    } else {
        read(&t.path)
    }
}

/// Write tag changes for a track (file or metabase).
pub fn write_t(t: &Track, current: &Fields, changes: &Fields) -> Result<()> {
    if crate::metabase::handles(t) {
        crate::metabase::write(t, changes)
    } else {
        write(&t.path, current, changes)
    }
}

/// Can barfoo change this file itself (tags in the file, optimising, pictures)?
pub fn writable(t: &Track) -> bool {
    t.subtrack == 0 && writes_into(&t.path)
}

/// Formats whose files barfoo writes tags into.
pub fn writes_into(path: &str) -> bool {
    matches!(ext(path).as_str(), "flac" | "mp3" | "m4a" | "mp4" | "wv" | "ogg" | "oga" | "opus")
}

pub fn ext(path: &str) -> String {
    Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// All tags of a file, by field name. "3/12" track and disc numbers are split into
/// number and total.
pub fn read(path: &str) -> Result<Fields> {
    read_with_pictures(path).map(|(f, _)| f)
}

/// A file's tags and how many pictures are embedded in it, from one opening of the file.
pub fn read_with_pictures(path: &str) -> Result<(Fields, usize)> {
    let (ictx, idx) = crate::decode::open_input(path)?;
    let pictures = ictx.streams().filter(|s| s.disposition().contains(ffmpeg_next::format::stream::Disposition::ATTACHED_PIC)).count();
    let mut f = Fields::new();
    let st = ictx.stream(idx).unwrap();
    for (k, v) in ictx.metadata().iter().chain(st.metadata().iter()) {
        let name = field_name(k);
        if NOT_TAGS.contains(&name.as_str()) || v.trim().is_empty() {
            continue;
        }
        let v = v.trim().to_string();
        match name.as_str() {
            "tracknumber" | "discnumber" => {
                let (n, total) = v.split_once('/').map(|(a, b)| (a.trim(), b.trim())).unwrap_or((&v, ""));
                f.entry(name.clone()).or_insert_with(|| n.to_string());
                if !total.is_empty() {
                    let key = if name == "tracknumber" { "totaltracks" } else { "totaldiscs" };
                    f.entry(key.into()).or_insert_with(|| total.to_string());
                }
            }
            _ => {
                // FFmpeg joins repeated Vorbis comments with ';'; show them as foobar2000 does.
                let v = if MULTI.contains(&name.as_str()) {
                    v.split(';').map(str::trim).filter(|x| !x.is_empty()).collect::<Vec<_>>().join("; ")
                } else {
                    v
                };
                f.entry(name).or_insert(v);
            }
        }
    }
    if ext(path) == "wv" {
        // FFmpeg shows only the first of several APEv2 values; lofty gives them all.
        if let Ok(ape) = read_wavpack_ape(path) {
            for field in MULTI {
                if let Some(vals) = ape.get(&ape_key(field)).and_then(|i| i.text_values()) {
                    let joined = vals.map(str::trim).filter(|v| !v.is_empty()).collect::<Vec<_>>().join("; ");
                    if !joined.is_empty() {
                        f.insert(field.to_string(), joined);
                    }
                }
            }
        }
    }
    Ok((f, pictures))
}

/// Tags for naming and for a converted file: the file's own tags when it has them, else
/// what the playlist knows (disc-image and cue-sheet tracks), plus technical fields.
pub fn fields(t: &Track) -> Fields {
    let mut f = if crate::metabase::handles(t) {
        crate::metabase::read(t).unwrap_or_default()
    } else if t.subtrack == 0 && !t.path.to_lowercase().ends_with(".cue") {
        read(&t.path).unwrap_or_default()
    } else {
        Fields::new()
    };
    for (k, v) in [("title", &t.title), ("artist", &t.artist), ("album", &t.album), ("tracknumber", &t.track_no), ("date", &t.year)] {
        if !v.is_empty() {
            f.entry(k.into()).or_insert_with(|| v.clone());
        }
    }
    let p = Path::new(&t.path);
    f.insert("filename".into(), p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
    f.insert("filename_ext".into(), p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
    f.insert("codec".into(), t.codec.to_uppercase());
    f.insert("samplerate".into(), t.rate.to_string());
    f.insert("bitspersample".into(), t.bits.to_string());
    f.insert("channels".into(), t.channels.to_string());
    if t.subtrack > 0 {
        f.insert("subsong".into(), t.subtrack.to_string());
    }
    f
}

/// Technical fields added by `fields`, which are not tags and are never written.
pub const TECHNICAL: &[&str] = &["filename", "filename_ext", "codec", "samplerate", "bitspersample", "channels", "subsong"];

/// The tags of `f` worth writing to another file.
pub fn writable_fields(f: &Fields) -> impl Iterator<Item = (&String, &String)> {
    f.iter().filter(|(k, v)| !TECHNICAL.contains(&k.as_str()) && !v.is_empty())
}

/// Vorbis comment name for a field (FLAC, Ogg).
pub fn vorbis_key(field: &str) -> String {
    match field {
        "album artist" => "ALBUMARTIST".into(),
        _ => field.to_uppercase().replace(' ', "_"),
    }
}

/// APEv2 item name for a field (WavPack).
pub fn ape_key(field: &str) -> String {
    match field {
        "date" => "Year".into(),
        "tracknumber" => "Track".into(),
        "discnumber" => "Disc".into(),
        "album artist" => "Album Artist".into(),
        _ => {
            let mut c = field.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
        }
    }
}

/// FFmpeg's generic metadata keys for `f`, with track and disc totals folded in as "n/total".
pub fn ffmpeg_pairs(f: &Fields) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in f {
        if TECHNICAL.contains(&k.as_str()) {
            continue;
        }
        let key = match k.as_str() {
            "totaltracks" | "totaldiscs" => continue,
            "album artist" => "album_artist".to_string(),
            "tracknumber" => "track".to_string(),
            "discnumber" => "disc".to_string(),
            _ => k.clone(),
        };
        let total = match k.as_str() {
            "tracknumber" => f.get("totaltracks"),
            "discnumber" => f.get("totaldiscs"),
            _ => None,
        };
        let value = match total.filter(|t| !t.is_empty() && !v.is_empty()) {
            Some(t) => format!("{v}/{t}"),
            None => v.clone(),
        };
        out.push((key, value));
    }
    // A total without its number still has to change something.
    for (total, num, key) in [("totaltracks", "tracknumber", "track"), ("totaldiscs", "discnumber", "disc")] {
        if f.contains_key(total) && !f.contains_key(num) {
            out.push((key.into(), String::new()));
        }
    }
    out
}

/// Write `changes` (field → new value; empty removes the field) to a file. `current` is the
/// file's tags as read, needed to keep track/disc numbers and totals together.
pub fn write(path: &str, current: &Fields, changes: &Fields) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    match ext(path).as_str() {
        "flac" => write_flac(path, changes),
        "wv" => write_wavpack(path, current, changes),
        "mp3" | "m4a" | "mp4" | "ogg" | "oga" | "opus" => write_ffmpeg(path, current, changes),
        e => bail!("cannot write tags to .{e} files"),
    }
}

fn write_flac(path: &str, changes: &Fields) -> Result<()> {
    let mut cmd = crate::config::tool("metaflac");
    cmd.arg("--preserve-modtime").arg("--no-utf8-convert");
    for (field, value) in changes {
        let key = vorbis_key(field);
        // Other spellings of the same field that would otherwise survive the edit.
        let aliases: &[&str] = match field.as_str() {
            "album artist" => &["ALBUM ARTIST", "ALBUM_ARTIST"],
            "totaltracks" => &["TRACKTOTAL"],
            "totaldiscs" => &["DISCTOTAL"],
            "date" => &["YEAR"],
            // FFmpeg writes a comment as DESCRIPTION, and reads either back as the comment.
            "comment" => &["DESCRIPTION"],
            _ => &[],
        };
        cmd.arg(format!("--remove-tag={key}"));
        for a in aliases {
            cmd.arg(format!("--remove-tag={a}"));
        }
        for v in split_values(field, value) {
            cmd.arg(format!("--set-tag={key}={v}"));
        }
    }
    cmd.arg(path);
    let out = cmd.output().context("run metaflac")?;
    if !out.status.success() {
        bail!("metaflac: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Fields that hold several values, typed as "a; b" (foobar2000's default list).
const MULTI: &[&str] = &["artist", "album artist", "producer", "composer", "performer", "genre", "style"];

fn split_values<'a>(field: &str, value: &'a str) -> Vec<&'a str> {
    if value.is_empty() {
        return vec![];
    }
    if MULTI.contains(&field) {
        value.split(';').map(str::trim).filter(|v| !v.is_empty()).collect()
    } else {
        vec![value]
    }
}

/// Track/disc number and total are one tag in most formats: add the unchanged half.
fn with_partners(current: &Fields, changes: &Fields) -> Fields {
    let mut merged = Fields::new();
    for (k, v) in changes {
        merged.insert(k.clone(), v.clone());
        let partner = match k.as_str() {
            "tracknumber" => "totaltracks",
            "totaltracks" => "tracknumber",
            "discnumber" => "totaldiscs",
            "totaldiscs" => "discnumber",
            _ => continue,
        };
        if !changes.contains_key(partner) {
            if let Some(v) = current.get(partner) {
                merged.insert(partner.into(), v.clone());
            }
        }
    }
    merged
}

fn read_wavpack_ape(path: &str) -> Result<lofty::ape::ApeTag> {
    use lofty::config::ParseOptions;
    use lofty::file::AudioFile;
    let wv = lofty::wavpack::WavPackFile::read_from(&mut crate::vfs::File::open(path)?, ParseOptions::new()).context("read WavPack tags")?;
    Ok(wv.ape().cloned().unwrap_or_default())
}

fn save_ape(path: &str, ape: &lofty::ape::ApeTag) -> Result<()> {
    use lofty::tag::TagExt;
    ape.save_to_path(path, lofty::config::WriteOptions::default()).context("write WavPack tags")
}

/// WavPack keeps an APEv2 tag at the end of the file, edited in place with lofty (FFmpeg
/// can't write WavPack files that carry cover art).
fn write_wavpack(path: &str, current: &Fields, changes: &Fields) -> Result<()> {
    use lofty::ape::ApeItem;
    use lofty::tag::ItemValue;
    let mut ape = read_wavpack_ape(path)?;
    let merged = with_partners(current, changes);
    for (field, value) in &merged {
        let (key, value) = match field.as_str() {
            "totaltracks" | "totaldiscs" => continue,
            "tracknumber" | "discnumber" => {
                let total = merged.get(if field == "tracknumber" { "totaltracks" } else { "totaldiscs" }).filter(|t| !t.is_empty());
                (ape_key(field), match total {
                    Some(t) if !value.is_empty() => format!("{value}/{t}"),
                    _ => value.clone(),
                })
            }
            _ => (ape_key(field), value.clone()),
        };
        let aliases: &[&str] = match field.as_str() {
            "date" => &["Date"],
            "album artist" => &["AlbumArtist", "Album_Artist"],
            _ => &[],
        };
        ape.remove(&key);
        for a in aliases {
            ape.remove(a);
        }
        let values = split_values(field, &value);
        if !values.is_empty() {
            // APEv2 separates several values with NUL.
            let item = ApeItem::new(key.clone(), ItemValue::Text(values.join("\0"))).map_err(|e| anyhow::anyhow!("{key}: {e}"))?;
            ape.insert(item);
        }
    }
    save_ape(path, &ape)
}

/// After FFmpeg rewrote an MP3 into `tmp`, keep only the tags it wrote and put the original
/// audio back, byte for byte. FFmpeg writes a fresh Xing/Info header frame of its own, adds one
/// to files that had none, and labels it "Lavf", which makes decoders skip 529 more samples at
/// the start: the audio, header frame included, is not FFmpeg's to change.
fn keep_mp3_audio(path: &str, tmp: &Path) -> Result<()> {
    let original = std::fs::read(path).with_context(|| format!("read {path}"))?;
    let rewritten = std::fs::read(tmp).context("read FFmpeg's copy")?;
    let (s1, e1) = crate::mp3fix::audio_region(&original);
    let (s2, e2) = crate::mp3fix::audio_region(&rewritten);
    let mut out = Vec::with_capacity(original.len());
    out.extend_from_slice(&rewritten[..s2]);
    out.extend_from_slice(&original[s1..e1]);
    out.extend_from_slice(&rewritten[e2..]);
    std::fs::write(tmp, out).context("write the tagged copy")
}

/// The ID3v2 version barfoo writes MP3 tags as (FFmpeg's `-id3v2_version`): 2.4, as
/// foobar2000 does, with multiple values and UTF-8 text.
const MP3_ID3V2: &str = "4";

fn write_ffmpeg(path: &str, current: &Fields, changes: &Fields) -> Result<()> {
    let merged = with_partners(current, changes);
    let p = Path::new(path);
    let tmp = p.with_file_name(format!(".{}.barfoo-tags.{}", p.file_stem().unwrap_or_default().to_string_lossy(), ext(path)));
    let mut cmd = crate::config::tool("ffmpeg");
    cmd.args(["-nostdin", "-v", "error", "-y", "-i"]).arg(path).args(["-map", "0", "-c", "copy", "-map_metadata", "0"]);
    let ogg = matches!(ext(path).as_str(), "ogg" | "oga" | "opus");
    for (k, v) in ffmpeg_pairs(&merged) {
        // Ogg keeps its tags on the stream, the other formats on the file.
        cmd.arg(if ogg { "-metadata:s:a:0" } else { "-metadata" }).arg(format!("{k}={v}"));
    }
    if ext(path) == "mp3" {
        cmd.args(["-id3v2_version", MP3_ID3V2]);
    }
    cmd.arg(&tmp);
    let out = cmd.output().context("run ffmpeg")?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        bail!("ffmpeg: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if ext(path) == "mp3" {
        if let Err(e) = keep_mp3_audio(path, &tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replace {path}"))?;
    if matches!(ext(path).as_str(), "m4a" | "mp4") {
        // FFmpeg's MP4 writer only knows the iTunes fields; the rest (ReplayGain, performer,
        // MusicBrainz ids...) are freeform atoms, put back with lofty.
        let mut free = Fields::new();
        for (k, v) in current.iter().chain(changes.iter()) {
            if !MP4_NATIVE.contains(&k.as_str()) && !TECHNICAL.contains(&k.as_str()) {
                free.insert(k.clone(), v.clone());
            }
        }
        write_mp4_freeform(path, &free)?;
    }
    Ok(())
}

/// Fields FFmpeg writes to MP4 as iTunes atoms.
const MP4_NATIVE: &[&str] = &[
    "title", "artist", "album artist", "album", "date", "tracknumber", "totaltracks", "discnumber", "totaldiscs", "genre",
    "composer", "comment", "copyright", "grouping", "lyrics", "description",
];

/// Set (or with an empty value remove) `----:com.apple.iTunes:NAME` atoms.
fn write_mp4_freeform(path: &str, fields: &Fields) -> Result<()> {
    use lofty::config::{ParseOptions, WriteOptions};
    use lofty::file::AudioFile;
    use lofty::mp4::{Atom, AtomData, AtomIdent, Mp4File};
    use lofty::tag::TagExt;
    if fields.is_empty() {
        return Ok(());
    }
    let mp4 = Mp4File::read_from(&mut std::fs::File::open(path)?, ParseOptions::new()).context("read MP4 tags")?;
    let mut ilst = mp4.ilst().cloned().unwrap_or_default();
    for (k, v) in fields {
        // foobar2000 writes ReplayGain names in lower case, everything else in upper case.
        let name = if k.starts_with("replaygain_") { k.clone() } else { k.to_uppercase() };
        let ident = AtomIdent::Freeform { mean: "com.apple.iTunes".into(), name: name.into() };
        let _ = ilst.remove(&ident).count();
        if !v.is_empty() {
            ilst.insert(Atom::new(ident.into_owned(), AtomData::UTF8(v.clone())));
        }
    }
    ilst.save_to_path(path, WriteOptions::default()).context("write MP4 tags")?;
    Ok(())
}

/// Rewrite a file through FFmpeg with the audio copied: `extra` adds arguments (tag removal,
/// faststart...). Keeps permissions; the original is replaced only when the copy succeeded.
fn remux(path: &str, extra: &[&str], keep_tags: bool) -> Result<()> {
    let p = Path::new(path);
    let tmp = p.with_file_name(format!(".{}.barfoo-tmp.{}", p.file_stem().unwrap_or_default().to_string_lossy(), ext(path)));
    let mut cmd = crate::config::tool("ffmpeg");
    cmd.args(["-nostdin", "-v", "error", "-y", "-i"]).arg(path).args(["-c", "copy"]);
    if keep_tags {
        cmd.args(["-map", "0", "-map_metadata", "0"]);
    }
    cmd.args(extra);
    if ext(path) == "mp3" {
        if keep_tags {
            cmd.args(["-id3v2_version", MP3_ID3V2]);
        }
    }
    cmd.arg(&tmp);
    let out = cmd.output().context("run ffmpeg")?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        bail!("ffmpeg: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if ext(path) == "mp3" {
        if let Err(e) = keep_mp3_audio(path, &tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replace {path}"))?;
    Ok(())
}

fn metaflac(path: &str, args: &[&str]) -> Result<()> {
    let out = crate::config::tool("metaflac").arg("--preserve-modtime").args(args).arg(path).output().context("run metaflac")?;
    if !out.status.success() {
        bail!("metaflac: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Utilities > Optimize file layout: tags ahead of the audio with modest padding (FLAC 4 KiB),
/// or with `minimize` no padding at all. MP4 gets its index moved to the front (faststart).
/// MP3, Ogg and WavPack are rewritten without padding either way.
pub fn optimize(path: &str, minimize: bool) -> Result<()> {
    match ext(path).as_str() {
        "flac" => {
            metaflac(path, &["--remove", "--block-type=PADDING", "--dont-use-padding"])?;
            if !minimize {
                metaflac(path, &["--add-padding=4096"])?;
            }
            Ok(())
        }
        "m4a" | "mp4" => {
            let current = read(path)?;
            remux(path, &["-movflags", "+faststart"], true)?;
            let free: Fields = current.into_iter().filter(|(k, _)| !MP4_NATIVE.contains(&k.as_str())).collect();
            write_mp4_freeform(path, &free)
        }
        // The APEv2 tag sits after the audio and has no padding: saving it again tidies it.
        "wv" => save_ape(path, &read_wavpack_ape(path)?),
        "mp3" | "ogg" | "oga" | "opus" => remux(path, &[], true),
        e => bail!("can't optimise .{e} files"),
    }
}

/// Utilities > Rewrite file tags: write the file's tags back out (FLAC Vorbis comments
/// re-serialised; MP3 as ID3v2.4 without ID3v1; other formats rewritten whole).
pub fn rewrite(path: &str) -> Result<()> {
    let current = read(path)?;
    match ext(path).as_str() {
        "flac" => {
            metaflac(path, &["--remove-all-tags"])?;
            write_flac(path, &current)
        }
        "m4a" | "mp4" => {
            remux(path, &[], true)?;
            let free: Fields = current.into_iter().filter(|(k, _)| !MP4_NATIVE.contains(&k.as_str())).collect();
            write_mp4_freeform(path, &free)
        }
        "wv" => save_ape(path, &read_wavpack_ape(path)?),
        "mp3" | "ogg" | "oga" | "opus" => remux(path, &[], true),
        e => bail!("can't rewrite tags of .{e} files"),
    }
}

/// Utilities > Remove tags: every tag and embedded picture goes; the audio stays as it is.
pub fn remove_all(path: &str) -> Result<()> {
    match ext(path).as_str() {
        "flac" => {
            metaflac(path, &["--remove-all-tags"])?;
            metaflac(path, &["--remove", "--block-type=PICTURE"])
        }
        "wv" => {
            use lofty::tag::TagExt;
            lofty::ape::ApeTag::new().remove_from_path(path, lofty::config::WriteOptions::default()).context("remove WavPack tags")?;
            Ok(())
        }
        "mp3" => remux(path, &["-map", "0:a", "-map_metadata", "-1", "-id3v2_version", "0", "-write_id3v1", "0"], false),
        "ogg" | "oga" | "opus" => remux(path, &["-map", "0:a", "-map_metadata", "-1", "-map_metadata:s:a", "-1"], false),
        "m4a" | "mp4" => remux(path, &["-map", "0:a", "-map_metadata", "-1", "-map_chapters", "-1"], false),
        e => bail!("can't remove tags from .{e} files"),
    }
}

/// Does the file carry an embedded picture?
pub fn has_picture(path: &str) -> bool {
    ff_input(path).is_some_and(|ictx| ictx.streams().any(|s| s.disposition().contains(ffmpeg_next::format::stream::Disposition::ATTACHED_PIC)))
}

fn ff_input(path: &str) -> Option<ffmpeg_next::format::context::Input> {
    ffmpeg_next::format::input(&path).ok()
}

/// Drop embedded pictures.
pub fn clear_pictures(path: &str) -> Result<()> {
    if !has_picture(path) {
        return Ok(());
    }
    match ext(path).as_str() {
        "flac" => metaflac(path, &["--remove", "--block-type=PICTURE"]),
        "wv" => {
            let mut ape = read_wavpack_ape(path)?;
            for k in lofty::picture::APE_PICTURE_TYPES {
                ape.remove(k);
            }
            save_ape(path, &ape)
        }
        "m4a" | "mp4" => {
            let current = read(path)?;
            remux(path, &["-map", "-0:v"], true)?;
            let free: Fields = current.into_iter().filter(|(k, _)| !MP4_NATIVE.contains(&k.as_str())).collect();
            write_mp4_freeform(path, &free)
        }
        _ => remux(path, &["-map", "-0:v"], true),
    }
}

/// Save the file's first embedded picture beside it as folder.jpg, folder.png or folder.bmp
/// (named for what the picture is), unless the folder already has a picture of its own
/// (folder, cover or front, in any of those formats). Returns the file written, if any.
pub fn extract_cover(path: &str) -> Result<Option<std::path::PathBuf>> {
    use ffmpeg_next::codec::Id;
    let Some(dir) = Path::new(path).parent() else { return Ok(None) };
    if crate::art::default_image(&crate::art::images(&dir.to_string_lossy())).is_some() {
        return Ok(None);
    }
    let Some(ictx) = ff_input(path) else { return Ok(None) };
    let pic = ictx.streams().find(|s| s.disposition().contains(ffmpeg_next::format::stream::Disposition::ATTACHED_PIC));
    let Some(pic) = pic else { return Ok(None) };
    let ext = match pic.parameters().id() {
        Id::MJPEG => "jpg",
        Id::PNG => "png",
        Id::BMP => "bmp",
        other => bail!("the embedded picture is {other:?}, which barfoo doesn't use as album art"),
    };
    let index = pic.index().to_string();
    drop(ictx);
    let dest = dir.join(format!("folder.{ext}"));
    let out = crate::config::tool("ffmpeg")
        .args(["-nostdin", "-v", "error", "-n", "-i"])
        .arg(path)
        .args(["-map", &format!("0:{index}"), "-c", "copy", "-frames:v", "1", "-f", "image2"])
        .arg(&dest)
        .output()
        .context("run ffmpeg")?;
    if !out.status.success() {
        bail!("ffmpeg: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(Some(dest))
}

/// Utilities > Sanitize tags.
#[derive(Clone, Debug)]
pub struct Sanitize {
    pub retain: Vec<String>,
    pub keep_replaygain: bool,
    pub year_only: bool,
    pub drop_single_disc: bool,
    pub pictures: Pictures,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pictures {
    Keep,
    Clear,
    /// Save the front cover beside the file (unless the folder has a picture), then clear.
    MoveToFolder,
}

pub const SANITIZE_RETAIN: &str = "title,artist,album,album artist,tracknumber,discnumber,totaltracks,totaldiscs,genre,date";

/// The tag changes sanitising would make to a file with these tags.
pub fn sanitize_changes(current: &Fields, s: &Sanitize) -> Fields {
    let mut changes = Fields::new();
    for k in current.keys() {
        let keep = s.retain.iter().any(|r| r == k) || (s.keep_replaygain && (k.starts_with("replaygain_") || k == "itunnorm"));
        if !keep {
            changes.insert(k.clone(), String::new());
        }
    }
    if s.year_only {
        if let Some(d) = current.get("date") {
            let y: String = d.chars().take(4).collect();
            if y != *d && y.chars().all(|c| c.is_ascii_digit()) && s.retain.iter().any(|r| r == "date") {
                changes.insert("date".into(), y);
            }
        }
    }
    if s.drop_single_disc && current.get("totaldiscs").map(String::as_str) == Some("1") {
        changes.insert("discnumber".into(), String::new());
        changes.insert("totaldiscs".into(), String::new());
    }
    changes
}

pub fn sanitize(path: &str, s: &Sanitize) -> Result<()> {
    let current = read(path)?;
    write(path, &current, &sanitize_changes(&current, s))?;
    match s.pictures {
        Pictures::Keep => Ok(()),
        Pictures::Clear => clear_pictures(path),
        Pictures::MoveToFolder => {
            extract_cover(path)?;
            clear_pictures(path)
        }
    }
}

#[cfg(test)]
mod rewrite_live {
    /// Runs each MP3 operation on a copy and checks the audio bytes are the original's:
    /// BARFOO_REWRITE_FILE=<copy> cargo test rewrite_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn mp3_operations_keep_audio() {
        let p = std::env::var("BARFOO_REWRITE_FILE").unwrap();
        let orig = std::fs::read(&p).unwrap();
        let (s, e) = crate::mp3fix::audio_region(&orig);
        let audio = orig[s..e].to_vec();
        let tags0 = super::read(&p).unwrap();
        let check = |label: &str| {
            let d = std::fs::read(&p).unwrap();
            let (s, e) = crate::mp3fix::audio_region(&d);
            let v = if d[..3] == *b"ID3" { format!("v2.{}", d[3]) } else { "no ID3v2".into() };
            let pics = super::read_with_pictures(&p).map(|(_, n)| n).unwrap_or(0);
            println!("{label:<16} audio {}  {v}  pictures {pics}", if d[s..e] == audio[..] { "SAME" } else { "CHANGED" });
        };
        super::rewrite(&p).unwrap();
        check("rewrite");
        let mut ch = crate::titlefmt::Fields::new();
        ch.insert("title".into(), "Edited ✓".into());
        ch.insert("artist".into(), "A; B".into());
        super::write(&p, &super::read(&p).unwrap(), &ch).unwrap();
        check("tag edit");
        let back = super::read(&p).unwrap();
        println!("  title {:?} artist {:?}; other tags kept: {}", back.get("title"), back.get("artist"),
            tags0.iter().filter(|(k, _)| *k != "title" && *k != "artist").all(|(k, v)| back.get(k) == Some(v)));
        super::optimize(&p, true).unwrap();
        check("optimize");
        super::clear_pictures(&p).unwrap();
        check("remove pictures");
        super::remove_all(&p).unwrap();
        check("remove tags");
    }
}
