// Ported from libFLAC (the read_metadata_* functions of src/libFLAC/stream_decoder.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Parsing the bodies of metadata blocks.
//!
//! The decoder reads a block's whole body into memory first, so parsing here is from a slice
//! and cannot run into the next block. What counts as malformed follows libFLAC: a block whose
//! contents do not fill its length exactly, or run past it, is rejected.

use super::format::{
    MetadataBlock, Picture, SeekPoint, StreamInfo, VorbisComment, BLOCK_APPLICATION, BLOCK_CUESHEET,
    BLOCK_PICTURE, BLOCK_SEEKTABLE, BLOCK_STREAMINFO, BLOCK_VORBIS_COMMENT, SEEKPOINT_LENGTH,
    STREAMINFO_LENGTH,
};

/// libFLAC refuses a tag block that claims more comments than this ("possibly malicious").
const MAX_COMMENTS: u32 = 100_000;

/// A cursor over a block body.
struct Body<'a> {
    rest: &'a [u8],
}

impl<'a> Body<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.rest.len() < n {
            return None;
        }
        let (head, tail) = self.rest.split_at(n);
        self.rest = tail;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u32_be(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u32_le(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn string(&mut self, n: usize) -> Option<String> {
        self.take(n).map(|b| String::from_utf8_lossy(b).into_owned())
    }
}

/// Parses the body of a metadata block of the given type. `None` means the block is malformed
/// by libFLAC's rules. Padding is not handled here (its body is never read into memory).
pub fn parse_block(block_type: u8, body: &[u8]) -> Option<MetadataBlock> {
    match block_type {
        BLOCK_STREAMINFO => parse_stream_info(body).map(MetadataBlock::StreamInfo),
        BLOCK_APPLICATION => {
            let (id, data) = body.split_first_chunk::<4>()?;
            Some(MetadataBlock::Application { id: *id, data: data.to_vec() })
        }
        BLOCK_SEEKTABLE => parse_seek_table(body).map(MetadataBlock::SeekTable),
        BLOCK_VORBIS_COMMENT => parse_vorbis_comment(body).map(MetadataBlock::VorbisComment),
        BLOCK_CUESHEET => cue_sheet_is_well_formed(body).then(|| MetadataBlock::CueSheet(body.to_vec())),
        BLOCK_PICTURE => parse_picture(body).map(MetadataBlock::Picture),
        _ => Some(MetadataBlock::Other { block_type, data: body.to_vec() }),
    }
}

/// A stream info block: 34 bytes, and libFLAC skips anything after them.
fn parse_stream_info(body: &[u8]) -> Option<StreamInfo> {
    let (fixed, _) = body.split_first_chunk::<STREAMINFO_LENGTH>()?;
    Some(StreamInfo::from_bytes(fixed))
}

fn parse_seek_table(body: &[u8]) -> Option<Vec<SeekPoint>> {
    if body.len() % SEEKPOINT_LENGTH != 0 {
        return None;
    }
    let points = body
        .chunks_exact(SEEKPOINT_LENGTH)
        .map(|p| SeekPoint {
            sample_number: u64::from_be_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]]),
            stream_offset: u64::from_be_bytes([p[8], p[9], p[10], p[11], p[12], p[13], p[14], p[15]]),
            frame_samples: u32::from(p[16]) << 8 | u32::from(p[17]),
        })
        .collect();
    Some(points)
}

fn parse_vorbis_comment(body: &[u8]) -> Option<VorbisComment> {
    let mut b = Body { rest: body };
    // The two counts alone take eight bytes; libFLAC sets them aside before anything else.
    let mut left = body.len().checked_sub(8)?;
    let vendor_length = b.u32_le()? as usize;
    if left < vendor_length {
        // libFLAC gives up on the contents here, and accepts the block as empty if nothing
        // but the two counts was in it.
        return (left == 0).then(VorbisComment::default);
    }
    left -= vendor_length;
    let vendor = b.string(vendor_length)?;
    let count = b.u32_le()?;
    if count > MAX_COMMENTS {
        return None;
    }
    let mut comments = Vec::new();
    for _ in 0..count {
        // A count that promises more comments than the block holds is accepted, as long as the
        // block ends exactly on a comment boundary.
        if left < 4 {
            break;
        }
        left -= 4;
        let length = b.u32_le()? as usize;
        if left < length {
            return None;
        }
        left -= length;
        comments.push(b.string(length)?);
    }
    (left == 0).then_some(VorbisComment { vendor, comments })
}

fn parse_picture(body: &[u8]) -> Option<Picture> {
    let mut b = Body { rest: body };
    let picture_type = b.u32_be()?;
    let mime_length = b.u32_be()? as usize;
    let mime_type = b.string(mime_length)?;
    let description_length = b.u32_be()? as usize;
    let description = b.string(description_length)?;
    let width = b.u32_be()?;
    let height = b.u32_be()?;
    let depth = b.u32_be()?;
    let colors = b.u32_be()?;
    let data_length = b.u32_be()? as usize;
    let data = b.take(data_length)?.to_vec();
    b.rest
        .is_empty()
        .then_some(Picture { picture_type, mime_type, description, width, height, depth, colors, data })
}

/// Walks a cue sheet the way libFLAC's reader does, to tell whether its contents fit its
/// length. The block itself is kept as raw bytes.
fn cue_sheet_is_well_formed(body: &[u8]) -> bool {
    fn walk(body: &[u8]) -> Option<bool> {
        let mut b = Body { rest: body };
        // Media catalog number, lead-in, the CD flag and 7 + 258 * 8 reserved bits.
        b.take(128 + 8 + 259)?;
        let tracks = b.u8()?;
        if tracks == 0 {
            return Some(false);
        }
        for _ in 0..tracks {
            // Offset, number, ISRC, flags and reserved bits.
            b.take(8 + 1 + 12 + 14)?;
            let indices = b.u8()?;
            // Each index: offset, number, three reserved bytes.
            b.take(usize::from(indices) * 12)?;
        }
        Some(b.rest.is_empty())
    }
    walk(body).unwrap_or(false)
}

/// The channel mask a tag block carries, if any: the value of the
/// `WAVEFORMATEXTENSIBLE_CHANNEL_MASK` comment, a hexadecimal number with an optional `0x`.
pub fn channel_mask(tags: &VorbisComment) -> Option<u32> {
    let value = tags.get("WAVEFORMATEXTENSIBLE_CHANNEL_MASK")?.trim();
    let digits = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")).unwrap_or(value);
    u32::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::format::BLOCK_PADDING;

    fn tag_block(vendor: &str, comments: &[&str], claimed: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        b.extend_from_slice(vendor.as_bytes());
        b.extend_from_slice(&claimed.to_le_bytes());
        for c in comments {
            b.extend_from_slice(&(c.len() as u32).to_le_bytes());
            b.extend_from_slice(c.as_bytes());
        }
        b
    }

    #[test]
    fn tags() {
        let body = tag_block("vendor", &["TITLE=a", "Artist=b"], 2);
        let Some(MetadataBlock::VorbisComment(vc)) = parse_block(BLOCK_VORBIS_COMMENT, &body) else {
            panic!("not parsed")
        };
        assert_eq!(vc.vendor, "vendor");
        assert_eq!(vc.comments, ["TITLE=a", "Artist=b"]);

        // More comments claimed than present, ending on a boundary: accepted, as libFLAC does.
        let body = tag_block("v", &["A=1"], 10);
        let Some(MetadataBlock::VorbisComment(vc)) = parse_block(BLOCK_VORBIS_COMMENT, &body) else {
            panic!("not parsed")
        };
        assert_eq!(vc.comments, ["A=1"]);

        // Trailing bytes, a comment running past the end, a short block, too many comments.
        let mut body = tag_block("v", &["A=1"], 1);
        body.push(0);
        assert!(parse_block(BLOCK_VORBIS_COMMENT, &body).is_none());
        let mut body = tag_block("v", &["A=1"], 1);
        body.truncate(body.len() - 1);
        assert!(parse_block(BLOCK_VORBIS_COMMENT, &body).is_none());
        assert!(parse_block(BLOCK_VORBIS_COMMENT, &[0, 0, 0]).is_none());
        assert!(parse_block(BLOCK_VORBIS_COMMENT, &tag_block("v", &[], 100_001)).is_none());
        // A vendor string longer than the block: malformed, except that libFLAC lets a block
        // of exactly the two counts through as empty.
        assert!(parse_block(BLOCK_VORBIS_COMMENT, &[9, 0, 0, 0, 1, 2, 3, 4, 5]).is_none());
        assert!(matches!(
            parse_block(BLOCK_VORBIS_COMMENT, &[4, 0, 0, 0, 1, 2, 3, 4]),
            Some(MetadataBlock::VorbisComment(vc)) if vc == VorbisComment::default()
        ));
    }

    #[test]
    fn channel_mask_forms() {
        let with = |v: &str| VorbisComment {
            vendor: String::new(),
            comments: vec![format!("waveformatextensible_channel_mask={v}")],
        };
        assert_eq!(channel_mask(&with("0x003F")), Some(0x3f));
        assert_eq!(channel_mask(&with("0X60f")), Some(0x60f));
        assert_eq!(channel_mask(&with("13")), Some(0x13));
        assert_eq!(channel_mask(&with("")), None);
        assert_eq!(channel_mask(&with("0xzz")), None);
        assert_eq!(channel_mask(&VorbisComment::default()), None);
    }

    #[test]
    fn seek_table_and_stream_info() {
        let mut body = Vec::new();
        for i in 0..3u64 {
            body.extend_from_slice(&(i * 4096).to_be_bytes());
            body.extend_from_slice(&(i * 1000).to_be_bytes());
            body.extend_from_slice(&4096u16.to_be_bytes());
        }
        let Some(MetadataBlock::SeekTable(points)) = parse_block(BLOCK_SEEKTABLE, &body) else {
            panic!("not parsed")
        };
        assert_eq!(points.len(), 3);
        assert_eq!(points[2], SeekPoint { sample_number: 8192, stream_offset: 2000, frame_samples: 4096 });
        body.push(0);
        assert!(parse_block(BLOCK_SEEKTABLE, &body).is_none());

        assert!(parse_block(BLOCK_STREAMINFO, &[0; 33]).is_none());
        assert!(parse_block(BLOCK_STREAMINFO, &[0; 40]).is_some());
        assert!(parse_block(BLOCK_APPLICATION, &[1, 2, 3]).is_none());
        assert!(matches!(
            parse_block(BLOCK_APPLICATION, b"abcdxyz"),
            Some(MetadataBlock::Application { id: [b'a', b'b', b'c', b'd'], data }) if data == b"xyz"
        ));
        assert!(matches!(parse_block(BLOCK_PADDING, &[0; 3]), Some(MetadataBlock::Other { block_type: 1, .. })));
        assert!(matches!(parse_block(99, &[7]), Some(MetadataBlock::Other { block_type: 99, .. })));
    }

    #[test]
    fn picture() {
        let mut body = Vec::new();
        body.extend_from_slice(&3u32.to_be_bytes());
        body.extend_from_slice(&9u32.to_be_bytes());
        body.extend_from_slice(b"image/png");
        body.extend_from_slice(&5u32.to_be_bytes());
        body.extend_from_slice(b"cover");
        for v in [640u32, 480, 24, 0, 4] {
            body.extend_from_slice(&v.to_be_bytes());
        }
        body.extend_from_slice(&[1, 2, 3, 4]);
        let Some(MetadataBlock::Picture(p)) = parse_block(BLOCK_PICTURE, &body) else { panic!("not parsed") };
        assert_eq!((p.picture_type, p.mime_type.as_str(), p.description.as_str()), (3, "image/png", "cover"));
        assert_eq!((p.width, p.height, p.depth, p.colors), (640, 480, 24, 0));
        assert_eq!(p.data, [1, 2, 3, 4]);
        body.push(0);
        assert!(parse_block(BLOCK_PICTURE, &body).is_none());
        body.truncate(body.len() - 2);
        assert!(parse_block(BLOCK_PICTURE, &body).is_none());
    }

    #[test]
    fn cue_sheet() {
        let mut body = vec![0u8; 128 + 8 + 259];
        body.push(2);
        for indices in [1u8, 0] {
            body.extend_from_slice(&[0; 8 + 1 + 12 + 14]);
            body.push(indices);
            body.extend_from_slice(&vec![0; usize::from(indices) * 12]);
        }
        assert!(matches!(parse_block(BLOCK_CUESHEET, &body), Some(MetadataBlock::CueSheet(raw)) if raw == body));
        body.push(0);
        assert!(parse_block(BLOCK_CUESHEET, &body).is_none());
        let mut none = vec![0u8; 128 + 8 + 259];
        none.push(0);
        assert!(parse_block(BLOCK_CUESHEET, &none).is_none());
    }
}
