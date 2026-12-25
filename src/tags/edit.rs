//! Changing the tags of MP3, Ogg and MP4 files with lofty: only what is asked for changes. Frames,
//! comments and atoms barfoo doesn't show stay, and so does the audio, byte for byte.

use super::{ext, field_name, split_values, vorbis_changes, with_partners, MULTI};
use crate::titlefmt::Fields;
use anyhow::{bail, Context, Result};
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::AudioFile;
use lofty::id3::v2::{CommentFrame, ExtendedTextFrame, Frame, FrameId, Id3v2Tag, TextInformationFrame, UnsynchronizedTextFrame};
use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst, Mp4File};
use lofty::ogg::tag::VorbisComments;
use lofty::tag::{Accessor, TagExt};
use lofty::TextEncoding;
use std::path::Path;

/// Replace a file by what `make` writes at the second path it is given, from the file at the first.
/// Keeps the permissions, and a link stays a link. When anything fails the file is left as it was.
pub fn replace(path: &str, make: impl FnOnce(&Path, &Path) -> Result<()>) -> Result<()> {
    let real = std::fs::canonicalize(path).with_context(|| format!("open {path}"))?;
    let name = real.file_stem().unwrap_or_default().to_string_lossy();
    let tmp = real.with_file_name(format!(".{name}.barfoo-tmp.{}", ext(path)));
    let all = || -> Result<()> {
        make(&real, &tmp)?;
        let made = std::fs::File::options().write(true).open(&tmp)?;
        // On the disk before it takes the original's place.
        made.sync_all()?;
        drop(made);
        std::fs::set_permissions(&tmp, std::fs::metadata(&real)?.permissions())?;
        Ok(std::fs::rename(&tmp, &real)?)
    };
    all().inspect_err(|_| drop(std::fs::remove_file(&tmp))).with_context(|| format!("replace {path}"))
}

/// The text frames with a field name of their own, as FFmpeg names them.
const FRAMES: &[(&str, &str)] = &[
    ("TIT2", "title"),
    ("TPE1", "artist"),
    ("TPE2", "album artist"),
    ("TALB", "album"),
    ("TDRC", "date"),
    ("TCON", "genre"),
    ("TCOM", "composer"),
    ("TPE3", "performer"),
    ("TCOP", "copyright"),
    ("TPUB", "publisher"),
    ("TENC", "encoded_by"),
    ("TLAN", "language"),
    ("TRCK", "tracknumber"),
    ("TPOS", "discnumber"),
    ("TIT1", "grouping"),
    ("TSOA", "album-sort"),
    ("TSOP", "artist-sort"),
    ("TSOT", "title-sort"),
    ("TDEN", "creation_time"),
];

/// Text frames without one: the field has the frame's id.
const PLAIN_FRAMES: &[&str] = &[
    "TBPM", "TDLY", "TEXT", "TFLT", "TIT3", "TKEY", "TMED", "TOAL", "TOFN", "TOLY", "TOPE", "TOWN", "TPE4", "TRSN", "TRSO", "TSRC", "TMOO", "TPRO", "TSST",
];

/// The field a frame is shown as; empty for one that isn't text.
fn field_of(frame: &Frame) -> String {
    let spoken = |kind: &str, description: &str, language: [u8; 3]| {
        let dash = if description.is_empty() { "" } else { "-" };
        field_name(&format!("{kind}-{description}{dash}{}", String::from_utf8_lossy(&language)))
    };
    match frame {
        Frame::UserText(t) => field_name(&t.description),
        Frame::Comment(c) => spoken("comment", &c.description, c.language),
        Frame::UnsynchronizedText(u) => spoken("lyrics", &u.description, u.language),
        Frame::Text(_) | Frame::Timestamp(_) => {
            let id = frame.id_str();
            FRAMES.iter().find(|(i, _)| *i == id).map_or_else(|| id.to_lowercase(), |(_, f)| f.to_string())
        }
        _ => String::new(),
    }
}

/// Put a field's value into the tag, or with an empty one take the field out.
fn set_frame(tag: &mut Id3v2Tag, field: &str, value: &str) {
    tag.retain(|f| field_of(f) != field);
    if value.is_empty() {
        return;
    }
    let id = FRAMES.iter().find(|(_, f)| *f == field).map(|(i, _)| i.to_string());
    let id = id.or_else(|| Some(field.to_uppercase()).filter(|f| PLAIN_FRAMES.contains(&f.as_str())));
    let lyrics = field.strip_prefix("lyrics-").and_then(|l| <[u8; 3]>::try_from(l.as_bytes()).ok());
    tag.insert(match (id, lyrics) {
        // Without a language, as FFmpeg writes it.
        _ if field == "comment" => Frame::Comment(CommentFrame::new(TextEncoding::UTF8, *b"und", "", value.to_string())),
        (Some(id), _) => Frame::Text(TextInformationFrame::new(FrameId::Valid(id.into()), TextEncoding::UTF8, value.to_string())),
        (_, Some(language)) => Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(TextEncoding::UTF8, language, "", value.to_string())),
        _ => Frame::UserText(ExtendedTextFrame::new(TextEncoding::UTF8, field.to_string(), value.to_string())),
    });
}

/// An MP3's ID3v2 tag, from the file's bytes.
fn id3v2(d: &[u8]) -> Result<Id3v2Tag> {
    // Without the audio, whose damage is no concern here.
    let mut head = d[..crate::mp3fix::audio_region(d).0].to_vec();
    if head.is_empty() {
        return Ok(Id3v2Tag::new());
    }
    head.resize(head.len() + 1024, 0);
    let read = lofty::mpeg::MpegFile::read_from(&mut std::io::Cursor::new(head), ParseOptions::new().read_properties(false)).context("read ID3v2 tags")?;
    Ok(read.id3v2().cloned().unwrap_or_default())
}

/// The fields that hold several values in an MP3, joined by "; ": FFmpeg gives only the first.
pub fn mp3_lists(path: &str) -> Result<Vec<(String, String)>> {
    let tag = id3v2(&crate::vfs::read(path)?)?;
    let all = tag.into_iter().filter_map(|f| {
        let field = field_of(&f);
        let text = match f {
            Frame::Text(t) => t.value.to_string(),
            Frame::UserText(t) => t.content.to_string(),
            _ => return None,
        };
        (MULTI.contains(&field.as_str()) && text.trim_end_matches('\0').contains('\0'))
            .then(|| (field, text.split('\0').map(str::trim).filter(|v| !v.is_empty()).collect::<Vec<_>>().join("; ")))
    });
    Ok(all.collect())
}

/// Write an MP3's tag again as ID3v2.4, with `changes`. An ID3v1 tag goes, as it would keep the old
/// text; an APEv2 tag stays. `current`: the tags as read.
pub fn mp3(path: &str, current: &Fields, changes: &Fields, pictures: bool) -> Result<()> {
    let merged = with_partners(current, changes);
    replace(path, |from, to| {
        let d = std::fs::read(from)?;
        let mut tag = id3v2(&d)?;
        if !pictures {
            tag.retain(|f| !matches!(f, Frame::Picture(_)));
        }
        let numbered = |f: &Fields, number: &str, total: &str| match (f.get(number), f.get(total)) {
            (Some(n), Some(t)) if !n.is_empty() && !t.is_empty() => format!("{n}/{t}"),
            (n, _) => n.cloned().unwrap_or_default(),
        };
        let mut set = |f: &Fields, k: &str, v: &str| match k {
            "tracknumber" | "totaltracks" | "discnumber" | "totaldiscs" => {
                let (number, total) = if k.ends_with("tracks") || k == "tracknumber" { ("tracknumber", "totaltracks") } else { ("discnumber", "totaldiscs") };
                set_frame(&mut tag, total, "");
                set_frame(&mut tag, number, &numbered(f, number, total));
            }
            _ => set_frame(&mut tag, k, v),
        };
        merged.iter().for_each(|(k, v)| set(&merged, k, v));
        // What only another tag holds (ID3v1, or APEv2 in a file without ID3v2), or what lofty
        // couldn't make out.
        let there: std::collections::HashSet<String> = (&tag).into_iter().map(field_of).collect();
        let lost = current.iter().filter(|(k, v)| {
            let k = match k.as_str() {
                "totaltracks" => "tracknumber",
                "totaldiscs" => "discnumber",
                k => k,
            };
            !merged.contains_key(k) && !v.is_empty() && !there.contains(k)
        });
        let lost: Vec<_> = lost.collect();
        for (k, v) in lost {
            match k.as_str() {
                "tracknumber" => set_frame(&mut tag, k, &numbered(current, k, "totaltracks")),
                "discnumber" => set_frame(&mut tag, k, &numbered(current, k, "totaldiscs")),
                "totaltracks" | "totaldiscs" => {}
                _ => set_frame(&mut tag, k, v),
            }
        }
        let mut out = Vec::with_capacity(d.len() + 4096);
        if !tag.is_empty() {
            tag.dump_to(&mut out, WriteOptions::default()).context("write ID3v2 tags")?;
        }
        let end = if d.len() >= 128 && &d[d.len() - 128..d.len() - 125] == b"TAG" { d.len() - 128 } else { d.len() };
        out.extend_from_slice(&d[crate::mp3fix::audio_region(&d).0.min(end)..end]);
        Ok(std::fs::write(to, out)?)
    })
}

/// Which Ogg stream a file holds, by its first packet, and its comments. None for a kind lofty
/// doesn't know (FLAC in Ogg).
fn ogg_comments(path: &Path) -> Result<Option<VorbisComments>> {
    use lofty::ogg::{OpusFile, SpeexFile, VorbisFile};
    let mut f = std::fs::File::open(path)?;
    let mut head = [0; 64];
    std::io::Read::read_exact(&mut f, &mut head)?;
    std::io::Seek::rewind(&mut f)?;
    let packet = &head[(27 + head[26] as usize).min(56)..];
    let how = ParseOptions::new().read_properties(false);
    Ok(Some(match packet {
        [1, b'v', b'o', b'r', b'b', b'i', b's', ..] => VorbisFile::read_from(&mut f, how)?.vorbis_comments().clone(),
        [b'O', b'p', b'u', b's', b'H', ..] => OpusFile::read_from(&mut f, how)?.vorbis_comments().clone(),
        [b'S', b'p', b'e', b'e', b'x', ..] => SpeexFile::read_from(&mut f, how)?.vorbis_comments().clone(),
        _ => return Ok(None),
    }))
}

/// Change an Ogg file's comments. False when it is of a kind that can't be changed here.
pub fn ogg(path: &str, changes: &Fields, pictures: bool) -> Result<bool> {
    use lofty::ogg::OggPictureStorage;
    let Some(mut tag) = ogg_comments(Path::new(path)).with_context(|| format!("read the comments of {path}"))? else { return Ok(false) };
    let (remove, add) = vorbis_changes(changes);
    // In whatever case they are written: lofty's `remove` wants the very name.
    let there: Vec<String> = tag.items().map(|(k, _)| k.to_string()).filter(|k| remove.iter().any(|r| r.eq_ignore_ascii_case(k))).collect();
    for key in &there {
        let _ = tag.remove(key).count();
    }
    for (key, value) in add {
        tag.push(key, value.to_string());
    }
    while !pictures && !tag.pictures().is_empty() {
        tag.remove_picture(0);
    }
    replace(path, |from, to| {
        std::fs::copy(from, to)?;
        tag.save_to_path(to, WriteOptions::default()).context("write the comments")
    })?;
    Ok(true)
}

/// The iTunes text atoms and their fields, as FFmpeg names them.
const ATOMS: &[([u8; 4], &str)] = &[
    (*b"\xa9nam", "title"),
    (*b"\xa9ART", "artist"),
    (*b"aART", "album artist"),
    (*b"\xa9alb", "album"),
    (*b"\xa9day", "date"),
    (*b"\xa9gen", "genre"),
    (*b"\xa9wrt", "composer"),
    (*b"\xa9cmt", "comment"),
    (*b"cprt", "copyright"),
    (*b"\xa9grp", "grouping"),
    (*b"\xa9lyr", "lyrics"),
    (*b"desc", "description"),
    (*b"sonm", "sort_name"),
    (*b"soar", "sort_artist"),
    (*b"soaa", "sort_album_artist"),
    (*b"soal", "sort_album"),
    (*b"soco", "sort_composer"),
];

/// Is this the atom of `field`? Those without one of their own are named: `----:com.apple.iTunes:NAME`.
fn atom_is(atom: &AtomIdent, field: &str) -> bool {
    match atom {
        AtomIdent::Fourcc(id) => ATOMS.iter().any(|(i, f)| i == id && *f == field) || (id == b"gnre" && field == "genre"),
        AtomIdent::Freeform { name, .. } => field_name(name) == field,
    }
}

fn ilst(path: &Path) -> Result<Ilst> {
    let mp4 = Mp4File::read_from(&mut std::fs::File::open(path)?, ParseOptions::new().read_properties(false)).context("read MP4 tags")?;
    Ok(mp4.ilst().cloned().unwrap_or_default())
}

/// Change an MP4's tags.
pub fn mp4(path: &str, current: &Fields, changes: &Fields, pictures: bool) -> Result<()> {
    let merged = with_partners(current, changes);
    let mut tag = ilst(Path::new(path))?;
    let number = |k: &str| match merged.get(k).map(|v| v.trim()) {
        None | Some("") => Ok(None),
        Some(v) => v.parse::<u16>().map(|n| Some(u32::from(n))).map_err(|_| anyhow::anyhow!("MP4 files hold only numbers as {k}, not \"{v}\"")),
    };
    for (field, value) in &merged {
        tag.retain(|a| !atom_is(a.ident(), field));
        match field.as_str() {
            "tracknumber" | "totaltracks" => {
                let (n, total) = (number("tracknumber")?, number("totaltracks")?);
                tag.remove_track();
                n.into_iter().for_each(|n| tag.set_track(n));
                total.into_iter().for_each(|n| tag.set_track_total(n));
            }
            "discnumber" | "totaldiscs" => {
                let (n, total) = (number("discnumber")?, number("totaldiscs")?);
                tag.remove_disk();
                n.into_iter().for_each(|n| tag.set_disk(n));
                total.into_iter().for_each(|n| tag.set_disk_total(n));
            }
            _ if value.is_empty() => {}
            _ => {
                let ident = match ATOMS.iter().find(|(_, f)| f == field) {
                    Some((id, _)) => AtomIdent::Fourcc(*id),
                    // foobar2000 writes ReplayGain names in lower case, everything else in upper case.
                    None => {
                        let name = if field.starts_with("replaygain_") { field.clone() } else { field.to_uppercase() };
                        AtomIdent::Freeform { mean: "com.apple.iTunes".into(), name: name.into() }
                    }
                };
                tag.insert(Atom::new(ident, AtomData::UTF8(split_values(field, value).join("; "))));
            }
        }
    }
    if !pictures {
        tag.remove_pictures();
    }
    replace(path, |from, to| {
        std::fs::copy(from, to)?;
        tag.save_to_path(to, WriteOptions::default()).context("write MP4 tags")
    })
}

/// Give the MP4 `to`, which FFmpeg made from `from`, that one's own atoms: FFmpeg only knows some of
/// them. Without `tags` only the one that says how much silence the encoder added.
pub fn restore_mp4(from: &Path, to: &Path, tags: bool) -> Result<()> {
    let mut tag = ilst(from)?;
    if !tags {
        tag.retain(|a| atom_is(a.ident(), "itunsmpb"));
        if tag.is_empty() {
            return Ok(());
        }
    }
    tag.save_to_path(to, WriteOptions::default()).context("write MP4 tags")
}

/// Refuse a value a tag can't hold.
pub fn check(changes: &Fields) -> Result<()> {
    match changes.iter().find(|(_, v)| v.contains('\0')) {
        Some((k, _)) => bail!("{k} holds a NUL character"),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(v: &[(&str, &str)]) -> Fields {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    /// The sound of a file, decoded by barfoo.
    fn sound(path: &str) -> Vec<i32> {
        let mut d = crate::decode::Decoder::open(path, 0).unwrap();
        let mut all = Vec::new();
        while let Some(c) = d.next().unwrap() {
            all.extend(c.data);
        }
        all
    }

    /// Two seconds of noise in this kind of file; None without the ffmpeg program.
    fn made(dir: &Path, name: &str, args: &[&str]) -> Option<String> {
        crate::decode::init();
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let noise = "anoisesrc=d=2:a=0.1:seed=7,aformat=sample_rates=48000:channel_layouts=stereo";
        let out = crate::config::tool("ffmpeg").args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", noise]).args(args).arg(&path).output().ok()?;
        out.status.success().then(|| path.to_string_lossy().into_owned())
    }

    /// Each operation on a file that holds tags barfoo doesn't show: they stay, and so does the sound.
    #[test]
    fn edits_keep_the_rest() {
        let dir = std::env::temp_dir().join(format!("barfoo-edit-{}", std::process::id()));
        let get = |path: &str, k: &str| super::super::read(path).unwrap().get(k).cloned().unwrap_or_default();
        let write = |path: &str, c: &[(&str, &str)]| super::super::write(path, &super::super::read(path).unwrap(), &fields(c)).unwrap();
        let picture = |t| {
            // One red dot.
            let data = vec![
                137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
                8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0,
                0, 3, 1, 1, 0, 201, 254, 146, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
            ];
            lofty::picture::Picture::unchecked(data).pic_type(t).mime_type(lofty::picture::MimeType::Png).build()
        };

        if let Some(path) = made(&dir, "a.mp3", &["-metadata", "title=Old", "-metadata", "comment=c", "-write_id3v1", "1"]) {
            let mut d = std::fs::read(&path).unwrap();
            let mut tag = id3v2(&d).unwrap();
            let text = |id: &'static str, v: &str| Frame::Text(TextInformationFrame::new(FrameId::Valid(id.into()), TextEncoding::UTF8, v.to_string()));
            tag.insert(text("TPE1", "A\0B"));
            tag.insert(text("TRCK", "3/12"));
            tag.insert(Frame::UserText(ExtendedTextFrame::new(TextEncoding::UTF8, "TOTALTRACKS", "12")));
            tag.retain(|f| field_of(f) != "comment");
            tag.insert(Frame::Comment(CommentFrame::new(TextEncoding::UTF8, *b"eng", "", "spoken")));
            tag.insert(Frame::Picture(lofty::id3::v2::AttachedPictureFrame::new(TextEncoding::UTF8, picture(lofty::picture::PictureType::CoverFront))));
            tag.insert(Frame::UniqueFileIdentifier(lofty::id3::v2::UniqueFileIdentifierFrame::new("http://musicbrainz.org", vec![1, 2, 3])));
            tag.insert(Frame::Popularimeter(lofty::id3::v2::PopularimeterFrame::new("a@b", 196, 5)));
            let mut all = Vec::new();
            tag.dump_to(&mut all, WriteOptions::default()).unwrap();
            let start = crate::mp3fix::audio_region(&d).0;
            all.extend(d.split_off(start));
            std::fs::write(&path, &all).unwrap();
            let audio = |p: &str| {
                let d = std::fs::read(p).unwrap();
                let (s, e) = crate::mp3fix::audio_region(&d);
                d[s..e].to_vec()
            };
            let before = audio(&path);
            let hidden = |p: &str| id3v2(&std::fs::read(p).unwrap()).unwrap().into_iter().filter(|f| matches!(f.id_str(), "UFID" | "POPM")).count();
            assert_eq!((get(&path, "artist").as_str(), get(&path, "comment").as_str()), ("A; B", "spoken"));
            write(&path, &[("title", "Næste"), ("totaltracks", "20"), ("comment", "new"), ("lyrics-eng", "la")]);
            for (k, v) in [("title", "Næste"), ("artist", "A; B"), ("tracknumber", "3"), ("totaltracks", "20"), ("comment", "new"), ("lyrics-eng", "la")] {
                assert_eq!(get(&path, k), v, "{k}");
            }
            assert_eq!(hidden(&path), 2);
            assert!(super::super::has_picture(&path));
            let d = std::fs::read(&path).unwrap();
            assert!(d[..4] == *b"ID3\x04" && &d[d.len() - 128..d.len() - 125] != b"TAG");
            super::super::rewrite(&path).unwrap();
            super::super::clear_pictures(&path).unwrap();
            assert!(!super::super::has_picture(&path));
            write(&path, &[("comment", ""), ("artist", "")]);
            assert_eq!((get(&path, "artist"), get(&path, "comment")), (String::new(), String::new()));
            assert_eq!(hidden(&path), 2);
            assert!(audio(&path) == before);
            super::super::remove_all(&path).unwrap();
            assert!(super::super::read(&path).unwrap().is_empty());
        }
        // Only an ID3v1 tag: what it says moves to the new one.
        if let Some(path) = made(&dir, "b.mp3", &["-id3v2_version", "0"]) {
            let mut d = std::fs::read(&path).unwrap();
            let mut old = [0; 128];
            old[..6].copy_from_slice(b"TAGOld");
            old[33..36].copy_from_slice(b"Who");
            d.extend(old);
            std::fs::write(&path, d).unwrap();
            write(&path, &[("title", "New")]);
            assert_eq!((get(&path, "title").as_str(), get(&path, "artist").as_str()), ("New", "Who"));
        }

        for (name, codec) in [("a.ogg", "libvorbis"), ("a.opus", "libopus"), ("b.ogg", "flac")] {
            let Some(path) = made(&dir, name, &["-c:a", codec, "-metadata", "title=Old", "-metadata", "TOTALTRACKS=12", "-metadata", "track=3", "-metadata", "ALBUM ARTIST=X"]) else { continue };
            let before = sound(&path);
            if codec != "flac" {
                let mut tag = ogg_comments(Path::new(&path)).unwrap().unwrap();
                tag.push("ARTIST".into(), "A".into());
                tag.push("ARTIST".into(), "B".into());
                lofty::ogg::OggPictureStorage::insert_picture(&mut tag, picture(lofty::picture::PictureType::CoverFront), Some(Default::default())).unwrap();
                tag.save_to_path(&path, WriteOptions::default()).unwrap();
            }
            write(&path, &[("title", "New"), ("totaltracks", "20"), ("album artist", "Y")]);
            assert_eq!((get(&path, "title").as_str(), get(&path, "totaltracks").as_str()), ("New", "20"), "{name}");
            if codec != "flac" {
                assert_eq!((get(&path, "artist").as_str(), get(&path, "album artist").as_str()), ("A; B", "Y"), "{name}");
                let tag = ogg_comments(Path::new(&path)).unwrap().unwrap();
                assert_eq!(tag.get_all("ARTIST").count(), 2, "{name}");
                assert_eq!(lofty::ogg::OggPictureStorage::pictures(&tag).len(), 1, "{name}");
                super::super::clear_pictures(&path).unwrap();
                assert_eq!(lofty::ogg::OggPictureStorage::pictures(&ogg_comments(Path::new(&path)).unwrap().unwrap()).len(), 0);
            }
            super::super::rewrite(&path).unwrap();
            assert!(sound(&path) == before, "{name}");
        }

        if let Some(path) = made(&dir, "a.m4a", &["-c:a", "aac", "-metadata", "title=Old", "-metadata", "track=3/12", "-metadata", "genre=Rock"]) {
            let own = |name: &str, v: &str| Atom::new(AtomIdent::Freeform { mean: "com.apple.iTunes".into(), name: name.to_string().into() }, AtomData::UTF8(v.into()));
            let mut tag = ilst(Path::new(&path)).unwrap();
            tag.insert(own("iTunSMPB", " 00000000 00000400 0000020C 0000000000017700"));
            tag.insert(own("MusicBrainz Album Id", "xyz"));
            tag.insert_picture(picture(lofty::picture::PictureType::CoverFront));
            tag.save_to_path(&path, WriteOptions::default()).unwrap();
            let before = sound(&path);
            write(&path, &[("title", "New"), ("totaltracks", "20"), ("replaygain_track_gain", "-3.00 dB")]);
            super::super::optimize(&path, false).unwrap();
            super::super::rewrite(&path).unwrap();
            for (k, v) in [("title", "New"), ("genre", "Rock"), ("tracknumber", "3"), ("totaltracks", "20"), ("musicbrainz album id", "xyz"), ("replaygain_track_gain", "-3.00 dB")] {
                assert_eq!(get(&path, k), v, "{k}");
            }
            assert!(super::super::has_picture(&path));
            super::super::clear_pictures(&path).unwrap();
            assert!(!super::super::has_picture(&path));
            super::super::remove_all(&path).unwrap();
            assert!(super::super::read(&path).unwrap().is_empty());
            assert_eq!(ilst(Path::new(&path)).unwrap().into_iter().filter(|a| atom_is(a.ident(), "itunsmpb")).count(), 1);
            assert!(sound(&path) == before);
            // Refused, and as it was.
            let whole = std::fs::read(&path).unwrap();
            assert!(super::super::write(&path, &Fields::new(), &fields(&[("tracknumber", "A1")])).is_err());
            assert!(std::fs::read(&path).unwrap() == whole);
        }
        assert!(std::fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with('.')), "nothing left behind");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
