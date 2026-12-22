// Ported from libFLAC (src/libFLAC/stream_encoder_framing.c: FLAC__add_metadata_block;
// src/libFLAC/format.c: the seek table, Vorbis comment and picture checks;
// src/libFLAC/metadata_object.c: the seek table template functions).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Writing metadata blocks, and the checks and seek table helpers the encoder needs for them.

use super::error::{Error, Result};
use super::format::{
    MetadataBlock, Picture, SeekPoint, MAX_BLOCK_LENGTH, SEEKPOINT_LENGTH, SEEKPOINT_PLACEHOLDER, STREAMINFO_LENGTH,
};

/// Offsets inside a stream info block (header included) of the fields the encoder completes
/// when it finishes: see `update_metadata_` in stream_encoder.c.
pub const BLOCK_HEADER_LENGTH: usize = 4;

/// The 4-byte header of a metadata block.
fn block_header(out: &mut Vec<u8>, is_last: bool, block_type: u8, length: usize) -> Result<()> {
    // FLAC__ASSERT(metadata_length < (1u << FLAC__STREAM_METADATA_LENGTH_LEN)); and its double protection
    if length > MAX_BLOCK_LENGTH {
        return Err(Error::Encode("a metadata block is larger than the format allows (16 MiB)"));
    }
    out.push(u8::from(is_last) << 7 | (block_type & 0x7f));
    out.extend_from_slice(&(length as u32).to_be_bytes()[1..]);
    Ok(())
}

fn length_u32(len: usize) -> Result<u32> {
    u32::try_from(len).map_err(|_| Error::Encode("a metadata field is longer than 4 GiB"))
}

/// `FLAC__add_metadata_block`: appends one metadata block, header and body, to `out`.
///
/// A Vorbis comment is written with the vendor string it holds (C substitutes the library's
/// own; here the encoder puts the vendor it wants into the block before calling).
pub fn add_metadata_block(block: &MetadataBlock, is_last: bool, out: &mut Vec<u8>) -> Result<()> {
    let block_type = block.block_type();
    match block {
        MetadataBlock::StreamInfo(si) => {
            block_header(out, is_last, block_type, STREAMINFO_LENGTH)?;
            out.extend_from_slice(&si.to_bytes());
        }
        MetadataBlock::Padding(bytes) => {
            let n = *bytes as usize;
            block_header(out, is_last, block_type, n)?;
            out.resize(out.len() + n, 0);
        }
        MetadataBlock::Application { id, data } => {
            block_header(out, is_last, block_type, 4 + data.len())?;
            out.extend_from_slice(id);
            out.extend_from_slice(data);
        }
        MetadataBlock::SeekTable(points) => {
            block_header(out, is_last, block_type, points.len().saturating_mul(SEEKPOINT_LENGTH))?;
            for p in points {
                out.extend_from_slice(&p.sample_number.to_be_bytes());
                out.extend_from_slice(&p.stream_offset.to_be_bytes());
                // FLAC__bitwriter_write_raw_uint32 fails if the value needs more than 16 bits
                let frame_samples = u16::try_from(p.frame_samples)
                    .map_err(|_| Error::Encode("a seek point's frame size does not fit in 16 bits"))?;
                out.extend_from_slice(&frame_samples.to_be_bytes());
            }
        }
        MetadataBlock::VorbisComment(vc) => {
            let mut length = 4usize + vc.vendor.len() + 4;
            for c in &vc.comments {
                length = length.saturating_add(4 + c.len());
            }
            block_header(out, is_last, block_type, length)?;
            // The lengths in a Vorbis comment are little-endian, unlike the rest of FLAC.
            out.extend_from_slice(&length_u32(vc.vendor.len())?.to_le_bytes());
            out.extend_from_slice(vc.vendor.as_bytes());
            out.extend_from_slice(&length_u32(vc.comments.len())?.to_le_bytes());
            for c in &vc.comments {
                out.extend_from_slice(&length_u32(c.len())?.to_le_bytes());
                out.extend_from_slice(c.as_bytes());
            }
        }
        MetadataBlock::CueSheet(data) | MetadataBlock::Other { data, .. } => {
            block_header(out, is_last, block_type, data.len())?;
            out.extend_from_slice(data);
        }
        MetadataBlock::Picture(p) => {
            let length = (32usize + p.mime_type.len() + p.description.len()).saturating_add(p.data.len());
            block_header(out, is_last, block_type, length)?;
            out.extend_from_slice(&p.picture_type.to_be_bytes());
            out.extend_from_slice(&length_u32(p.mime_type.len())?.to_be_bytes());
            out.extend_from_slice(p.mime_type.as_bytes());
            out.extend_from_slice(&length_u32(p.description.len())?.to_be_bytes());
            out.extend_from_slice(p.description.as_bytes());
            out.extend_from_slice(&p.width.to_be_bytes());
            out.extend_from_slice(&p.height.to_be_bytes());
            out.extend_from_slice(&p.depth.to_be_bytes());
            out.extend_from_slice(&p.colors.to_be_bytes());
            out.extend_from_slice(&length_u32(p.data.len())?.to_be_bytes());
            out.extend_from_slice(&p.data);
        }
    }
    Ok(())
}

/// The 18 bytes of one seek point, as `update_metadata_` writes them back.
pub fn seek_point_bytes(p: &SeekPoint) -> [u8; SEEKPOINT_LENGTH] {
    let mut b = [0u8; SEEKPOINT_LENGTH];
    b[..8].copy_from_slice(&p.sample_number.to_be_bytes());
    b[8..16].copy_from_slice(&p.stream_offset.to_be_bytes());
    b[16..].copy_from_slice(&(p.frame_samples as u16).to_be_bytes());
    b
}

/// `FLAC__format_seektable_is_legal`: the table fits in a block, and sample numbers increase
/// strictly (placeholders may follow anything).
pub fn seektable_is_legal(points: &[SeekPoint]) -> bool {
    if points.len() as u64 * SEEKPOINT_LENGTH as u64 >= (1u64 << 24) {
        return false;
    }
    let mut prev_sample_number = 0u64;
    let mut got_prev = false;
    for p in points {
        if got_prev && p.sample_number != SEEKPOINT_PLACEHOLDER && p.sample_number <= prev_sample_number {
            return false;
        }
        prev_sample_number = p.sample_number;
        got_prev = true;
    }
    true
}

/// `FLAC__format_seektable_sort`: sorts the points by sample number, drops duplicates, and
/// turns the freed entries at the end into placeholders. Returns the number of unique points
/// (placeholders included, each counting as unique).
pub fn seektable_sort(points: &mut [SeekPoint]) -> usize {
    if points.is_empty() {
        return 0;
    }

    // C uses qsort, whose order among equal keys is unspecified; a stable sort is one of the
    // orders it may give.
    points.sort_by_key(|p| p.sample_number);

    // uniquify the seekpoints
    let mut first = true;
    let mut j = 0;
    for i in 0..points.len() {
        if points[i].sample_number != SEEKPOINT_PLACEHOLDER && !first && points[i].sample_number == points[j - 1].sample_number
        {
            continue;
        }
        first = false;
        points[j] = points[i];
        j += 1;
    }

    for p in &mut points[j..] {
        p.sample_number = SEEKPOINT_PLACEHOLDER;
        p.stream_offset = 0;
        p.frame_samples = 0;
    }

    j
}

/// What `FLAC__metadata_object_seektable_resize_points` puts in a new point.
const PLACEHOLDER_POINT: SeekPoint = SeekPoint { sample_number: SEEKPOINT_PLACEHOLDER, stream_offset: 0, frame_samples: 0 };

/// The most points a seek table block can hold.
const MAX_SEEK_POINTS: usize = ((1usize << 24) - 1) / SEEKPOINT_LENGTH;

/// `FLAC__metadata_object_seektable_resize_points`, for growing only: false if the table would
/// no longer fit in a block.
fn seektable_grow(points: &mut Vec<SeekPoint>, additional: u64) -> bool {
    let new_num_points = points.len() as u64 + additional;
    if new_num_points > MAX_SEEK_POINTS as u64 {
        return false;
    }
    points.resize(new_num_points as usize, PLACEHOLDER_POINT);
    true
}

/// `FLAC__metadata_object_seektable_template_append_placeholders`
#[allow(dead_code)]
pub fn seektable_template_append_placeholders(points: &mut Vec<SeekPoint>, num: u32) -> bool {
    seektable_grow(points, u64::from(num))
}

/// `FLAC__metadata_object_seektable_template_append_point`: a point to be filled in at the
/// frame that holds `sample_number`.
#[allow(dead_code)]
pub fn seektable_template_append_point(points: &mut Vec<SeekPoint>, sample_number: u64) -> bool {
    seektable_template_append_points(points, &[sample_number])
}

/// `FLAC__metadata_object_seektable_template_append_points`
#[allow(dead_code)]
pub fn seektable_template_append_points(points: &mut Vec<SeekPoint>, sample_numbers: &[u64]) -> bool {
    let start = points.len();
    if !seektable_grow(points, sample_numbers.len() as u64) {
        return false;
    }
    for (p, &sample_number) in points[start..].iter_mut().zip(sample_numbers) {
        *p = SeekPoint { sample_number, stream_offset: 0, frame_samples: 0 };
    }
    true
}

/// `FLAC__metadata_object_seektable_template_append_spaced_points`: `num` points spread evenly
/// over `total_samples`, the first at sample 0.
#[allow(dead_code)]
pub fn seektable_template_append_spaced_points(points: &mut Vec<SeekPoint>, num: u32, total_samples: u64) -> bool {
    if num > 0 && total_samples > 0 {
        let start = points.len();
        if !seektable_grow(points, u64::from(num)) {
            return false;
        }
        let num = u64::from(num);
        for (j, p) in points[start..].iter_mut().enumerate() {
            let j = j as u64;
            let sample_number = if total_samples < u64::MAX / num {
                // No risk of overflow
                total_samples * j / num
            } else {
                // Less precise, but can handle total_samples near UINT64_MAX
                total_samples / num * j
            };
            *p = SeekPoint { sample_number, stream_offset: 0, frame_samples: 0 };
        }
    }
    true
}

/// `FLAC__metadata_object_seektable_template_append_spaced_points_by_samples`: a point every
/// `samples` samples from 0 up to, not including, `total_samples`. At most 32768 points: beyond
/// that the spacing is widened.
///
/// `samples` is 32-bit in C; values that fit give the same table here.
pub fn seektable_template_append_spaced_points_by_samples(
    points: &mut Vec<SeekPoint>,
    mut samples: u64,
    total_samples: u64,
) -> bool {
    if samples > 0 && total_samples > 0 {
        let mut num = 1 + total_samples / samples; // 1+ for the first sample at 0
        // now account for the fact that we don't place a seekpoint at "total_samples" since samples are number from 0:
        if total_samples % samples == 0 {
            num -= 1;
        }

        // Put a strict upper bound on the number of allowed seek points.
        if num > 32768 {
            // Set the bound and recalculate samples accordingly.
            num = 32768;
            samples = total_samples / num;
        }

        let start = points.len();
        if !seektable_grow(points, num) {
            return false;
        }
        let mut sample = 0u64;
        for p in &mut points[start..] {
            *p = SeekPoint { sample_number: sample, stream_offset: 0, frame_samples: 0 };
            sample = sample.wrapping_add(samples);
        }
    }
    true
}

/// `FLAC__metadata_object_seektable_template_sort`: sorts and removes duplicates; with
/// `compact` the table is also shortened to the unique points.
#[allow(dead_code)]
pub fn seektable_template_sort(points: &mut Vec<SeekPoint>, compact: bool) {
    let unique = seektable_sort(points);
    if compact {
        points.truncate(unique);
    }
}

/// `utf8len_`: the length in bytes of the UTF-8 sequence at the start of `utf8`, or 0 if there
/// is no well-formed one. Overlong forms, surrogates and U+FFFE and U+FFFF are refused; the
/// obsolete 5 and 6-byte forms are accepted, as in C.
fn utf8len(utf8: &[u8]) -> usize {
    let b = |i: usize| utf8.get(i).copied().unwrap_or(0);
    let cont = |i: usize| b(i) & 0xC0 == 0x80;
    if b(0) & 0x80 == 0 {
        1
    } else if b(0) & 0xE0 == 0xC0 && cont(1) {
        if b(0) & 0xFE == 0xC0 {
            // overlong sequence check
            return 0;
        }
        2
    } else if b(0) & 0xF0 == 0xE0 && cont(1) && cont(2) {
        if b(0) == 0xE0 && b(1) & 0xE0 == 0x80 {
            // overlong sequence check
            return 0;
        }
        // illegal surrogates check (U+D800...U+DFFF and U+FFFE...U+FFFF)
        if b(0) == 0xED && b(1) & 0xE0 == 0xA0 {
            // D800-DFFF
            return 0;
        }
        if b(0) == 0xEF && b(1) == 0xBF && b(2) & 0xFE == 0xBE {
            // FFFE-FFFF
            return 0;
        }
        3
    } else if b(0) & 0xF8 == 0xF0 && cont(1) && cont(2) && cont(3) {
        if b(0) == 0xF0 && b(1) & 0xF0 == 0x80 {
            // overlong sequence check
            return 0;
        }
        4
    } else if b(0) & 0xFC == 0xF8 && cont(1) && cont(2) && cont(3) && cont(4) {
        if b(0) == 0xF8 && b(1) & 0xF8 == 0x80 {
            // overlong sequence check
            return 0;
        }
        5
    } else if b(0) & 0xFE == 0xFC && cont(1) && cont(2) && cont(3) && cont(4) && cont(5) {
        if b(0) == 0xFC && b(1) & 0xFC == 0x80 {
            // overlong sequence check
            return 0;
        }
        6
    } else {
        0
    }
}

/// True if `s` is made of sequences that [`utf8len`] accepts.
fn utf8_is_legal(mut s: &[u8]) -> bool {
    while !s.is_empty() {
        let n = utf8len(s);
        if n == 0 || n > s.len() {
            return false;
        }
        s = &s[n..];
    }
    true
}

/// `FLAC__format_vorbiscomment_entry_is_legal`: `NAME=value` with a name of printable ASCII
/// (0x20 to 0x7D, no `=`) and a value in UTF-8.
pub fn vorbiscomment_entry_is_legal(entry: &[u8]) -> bool {
    let mut s = 0;
    while s < entry.len() && entry[s] != b'=' {
        if entry[s] < 0x20 || entry[s] > 0x7D {
            return false;
        }
        s += 1;
    }
    if s == entry.len() {
        return false;
    }
    s += 1; // skip '='
    utf8_is_legal(&entry[s..])
}

/// `FLAC__format_picture_is_legal`: the MIME type is printable ASCII and the description is
/// UTF-8. On failure, says which.
pub fn picture_is_legal(picture: &Picture) -> std::result::Result<(), &'static str> {
    for &c in picture.mime_type.as_bytes() {
        if !(0x20..=0x7e).contains(&c) {
            return Err("MIME type string must contain only printable ASCII characters (0x20-0x7e)");
        }
    }
    if !utf8_is_legal(picture.description.as_bytes()) {
        return Err("description string must be valid UTF-8");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::format::{StreamInfo, VorbisComment};

    fn point(sample_number: u64, stream_offset: u64, frame_samples: u32) -> SeekPoint {
        SeekPoint { sample_number, stream_offset, frame_samples }
    }

    #[test]
    fn stream_info_block() {
        let si = StreamInfo {
            min_blocksize: 4096,
            max_blocksize: 4096,
            sample_rate: 44100,
            channels: 2,
            bits_per_sample: 16,
            ..StreamInfo::default()
        };
        let mut out = Vec::new();
        add_metadata_block(&MetadataBlock::StreamInfo(si.clone()), false, &mut out).unwrap();
        assert_eq!(&out[..4], &[0x00, 0, 0, 34]);
        assert_eq!(&out[4..], &si.to_bytes());
        // 44100 Hz, 2 channels, 16 bits
        assert_eq!(&out[14..18], &[0x0a, 0xc4, 0x42, 0xf0]);
    }

    #[test]
    fn vorbis_comment_block() {
        let vc = VorbisComment { vendor: "ab".into(), comments: vec!["T=1".into(), "ARTIST=é".into()] };
        let mut out = Vec::new();
        add_metadata_block(&MetadataBlock::VorbisComment(vc), true, &mut out).unwrap();
        let want: Vec<u8> = [
            &[0x84, 0, 0, 4 + 2 + 4 + 4 + 3 + 4 + 9][..],
            &[2, 0, 0, 0],
            b"ab",
            &[2, 0, 0, 0],
            &[3, 0, 0, 0],
            b"T=1",
            &[9, 0, 0, 0],
            "ARTIST=é".as_bytes(),
        ]
        .concat();
        assert_eq!(out, want);
    }

    #[test]
    fn picture_padding_seektable_and_raw_blocks() {
        let pic = Picture {
            picture_type: 3,
            mime_type: "image/png".into(),
            description: "d".into(),
            width: 1,
            height: 2,
            depth: 24,
            colors: 0,
            data: vec![9, 8, 7],
        };
        let mut out = Vec::new();
        add_metadata_block(&MetadataBlock::Picture(pic), false, &mut out).unwrap();
        assert_eq!(&out[..4], &[6, 0, 0, 32 + 9 + 1 + 3]);
        assert_eq!(&out[4..8], &[0, 0, 0, 3]);
        assert_eq!(&out[8..12], &[0, 0, 0, 9]);
        assert_eq!(&out[12..21], b"image/png");
        assert_eq!(&out[21..26], &[0, 0, 0, 1, b'd']);
        assert_eq!(&out[26..42], &[0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 24, 0, 0, 0, 0]);
        assert_eq!(&out[42..], &[0, 0, 0, 3, 9, 8, 7]);

        out.clear();
        add_metadata_block(&MetadataBlock::Padding(5), true, &mut out).unwrap();
        assert_eq!(out, [0x81, 0, 0, 5, 0, 0, 0, 0, 0]);

        out.clear();
        let points = vec![point(0x0102, 0x0304, 4096), PLACEHOLDER_POINT];
        add_metadata_block(&MetadataBlock::SeekTable(points.clone()), false, &mut out).unwrap();
        assert_eq!(&out[..4], &[3, 0, 0, 36]);
        assert_eq!(&out[4..22], &seek_point_bytes(&points[0]));
        assert_eq!(&out[4..22], &[0, 0, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 3, 4, 0x10, 0]);
        assert_eq!(&out[22..30], &[0xff; 8]);

        out.clear();
        add_metadata_block(&MetadataBlock::Application { id: *b"abcd", data: vec![1, 2] }, false, &mut out).unwrap();
        assert_eq!(out, [2, 0, 0, 6, b'a', b'b', b'c', b'd', 1, 2]);
        out.clear();
        add_metadata_block(&MetadataBlock::Other { block_type: 9, data: vec![7] }, true, &mut out).unwrap();
        assert_eq!(out, [0x89, 0, 0, 1, 7]);

        out.clear();
        assert!(add_metadata_block(&MetadataBlock::Padding(1 << 24), true, &mut out).is_err());
        assert!(add_metadata_block(&MetadataBlock::Padding((1 << 24) - 1), true, &mut out).is_ok());
    }

    #[test]
    fn seek_table_templates() {
        let mut points = Vec::new();
        // 10 seconds at 44.1 kHz over 1 000 000 samples: 0, 441000, 882000
        assert!(seektable_template_append_spaced_points_by_samples(&mut points, 441_000, 1_000_000));
        assert_eq!(points.iter().map(|p| p.sample_number).collect::<Vec<_>>(), [0, 441_000, 882_000]);
        // no point at the very end
        points.clear();
        assert!(seektable_template_append_spaced_points_by_samples(&mut points, 500, 1000));
        assert_eq!(points.iter().map(|p| p.sample_number).collect::<Vec<_>>(), [0, 500]);
        // capped at 32768 points
        points.clear();
        assert!(seektable_template_append_spaced_points_by_samples(&mut points, 1, 1_000_000));
        assert_eq!(points.len(), 32768);
        assert_eq!(points[1].sample_number, 1_000_000 / 32768);
        // nothing without a total
        points.clear();
        assert!(seektable_template_append_spaced_points_by_samples(&mut points, 100, 0));
        assert!(points.is_empty());

        assert!(seektable_template_append_spaced_points(&mut points, 4, 1000));
        assert_eq!(points.iter().map(|p| p.sample_number).collect::<Vec<_>>(), [0, 250, 500, 750]);
        assert!(seektable_template_append_placeholders(&mut points, 2));
        assert!(seektable_template_append_point(&mut points, 250));
        assert!(seektable_template_append_points(&mut points, &[10, 750]));
        assert!(!seektable_is_legal(&points));
        seektable_template_sort(&mut points, false);
        assert_eq!(
            points.iter().map(|p| p.sample_number).collect::<Vec<_>>(),
            [0, 10, 250, 500, 750, SEEKPOINT_PLACEHOLDER, SEEKPOINT_PLACEHOLDER, SEEKPOINT_PLACEHOLDER, SEEKPOINT_PLACEHOLDER]
        );
        assert!(seektable_is_legal(&points));
        seektable_template_sort(&mut points, true);
        // every placeholder counts as unique, so compacting keeps the two real ones and the
        // two that replaced the duplicates
        assert_eq!(points.len(), 9);

        assert!(!seektable_template_append_placeholders(&mut points, 1 << 20));
    }

    #[test]
    fn sort_keeps_the_first_of_duplicates() {
        let mut points = vec![point(4096, 100, 4096), point(0, 0, 4096), point(4096, 100, 4096), point(u64::MAX, 0, 0)];
        assert_eq!(seektable_sort(&mut points), 3);
        assert_eq!(points, [point(0, 0, 4096), point(4096, 100, 4096), PLACEHOLDER_POINT, PLACEHOLDER_POINT]);
    }

    #[test]
    fn tag_and_picture_checks() {
        assert!(vorbiscomment_entry_is_legal(b"TITLE=x"));
        assert!(vorbiscomment_entry_is_legal(b"a b=")); // lower case and spaces are allowed, and an empty value
        assert!(vorbiscomment_entry_is_legal("X=é€😀".as_bytes()));
        assert!(!vorbiscomment_entry_is_legal(b"TITLE"));
        assert!(!vorbiscomment_entry_is_legal(b"TI~LE=x"));
        assert!(!vorbiscomment_entry_is_legal("É=x".as_bytes()));
        assert!(!vorbiscomment_entry_is_legal(b"T=\xff"));
        assert!(!vorbiscomment_entry_is_legal(b"T=\xc0\x80")); // overlong
        assert!(!vorbiscomment_entry_is_legal(b"T=\xed\xa0\x80")); // surrogate
        assert!(!vorbiscomment_entry_is_legal("T=\u{ffff}".as_bytes()));
        assert!(!vorbiscomment_entry_is_legal(b"T=\xe2\x82")); // cut short
        assert!(vorbiscomment_entry_is_legal(b"=x")); // an empty name passes, as in C

        let mut pic = Picture { mime_type: "image/jpeg".into(), description: "Ünï".into(), ..Picture::default() };
        assert!(picture_is_legal(&pic).is_ok());
        pic.mime_type = "image/\u{7f}".into();
        assert!(picture_is_legal(&pic).is_err());
        pic.mime_type = "-->".into();
        pic.description = "\u{fffe}".into();
        assert!(picture_is_legal(&pic).is_err());
    }
}
