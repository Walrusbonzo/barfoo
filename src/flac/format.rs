// Ported from libFLAC (include/FLAC/format.h, src/libFLAC/format.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The limits of the FLAC format and the metadata types shared by the decoder and the encoder.

/// The four bytes every native FLAC stream starts with.
pub const STREAM_MARKER: [u8; 4] = *b"fLaC";

pub const MAX_CHANNELS: u32 = 8;
pub const MIN_BLOCK_SIZE: u32 = 16;
pub const MAX_BLOCK_SIZE: u32 = 65535;
pub const MIN_BITS_PER_SAMPLE: u32 = 4;
pub const MAX_BITS_PER_SAMPLE: u32 = 32;
/// The largest sample rate the stream info can hold (20 bits).
pub const MAX_SAMPLE_RATE: u32 = 1_048_575;
pub const MAX_LPC_ORDER: u32 = 32;
pub const MAX_FIXED_ORDER: u32 = 4;
pub const MIN_QLP_COEFF_PRECISION: u32 = 5;
pub const MAX_QLP_COEFF_PRECISION: u32 = 15;
pub const MAX_RICE_PARTITION_ORDER: u32 = 15;

/// Limits of the "subset" of FLAC that every decoder is expected to stream.
pub const SUBSET_MAX_BLOCK_SIZE_48000HZ: u32 = 4608;
pub const SUBSET_MAX_LPC_ORDER_48000HZ: u32 = 12;
pub const SUBSET_MAX_RICE_PARTITION_ORDER: u32 = 8;

/// Metadata block type codes (the low 7 bits of a block header's first byte).
pub const BLOCK_STREAMINFO: u8 = 0;
pub const BLOCK_PADDING: u8 = 1;
pub const BLOCK_APPLICATION: u8 = 2;
pub const BLOCK_SEEKTABLE: u8 = 3;
pub const BLOCK_VORBIS_COMMENT: u8 = 4;
pub const BLOCK_CUESHEET: u8 = 5;
pub const BLOCK_PICTURE: u8 = 6;

/// Length in bytes of the body of a stream info block.
pub const STREAMINFO_LENGTH: usize = 34;
/// Length in bytes of one seek point.
pub const SEEKPOINT_LENGTH: usize = 18;
/// Sample number that marks a seek point as an unused placeholder.
pub const SEEKPOINT_PLACEHOLDER: u64 = u64::MAX;
/// The largest metadata block body (24-bit length field).
pub const MAX_BLOCK_LENGTH: usize = (1 << 24) - 1;

/// The stream info block: what a decoder needs to know before the first frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamInfo {
    /// Smallest block size in samples used in the stream.
    pub min_blocksize: u32,
    /// Largest block size in samples. Equal to `min_blocksize` for a fixed-blocksize stream.
    pub max_blocksize: u32,
    /// Smallest frame size in bytes, 0 if unknown.
    pub min_framesize: u32,
    /// Largest frame size in bytes, 0 if unknown.
    pub max_framesize: u32,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Number of channels, 1 to 8.
    pub channels: u32,
    /// Bits per sample, 4 to 32.
    pub bits_per_sample: u32,
    /// Samples per channel in the whole stream, 0 if unknown.
    pub total_samples: u64,
    /// MD5 of the unencoded audio, all zero if not computed.
    pub md5: [u8; 16],
}

impl StreamInfo {
    /// Reads the 34-byte body of a stream info block.
    pub fn from_bytes(b: &[u8; STREAMINFO_LENGTH]) -> StreamInfo {
        let mut md5 = [0u8; 16];
        md5.copy_from_slice(&b[18..34]);
        StreamInfo {
            min_blocksize: u32::from(b[0]) << 8 | u32::from(b[1]),
            max_blocksize: u32::from(b[2]) << 8 | u32::from(b[3]),
            min_framesize: u32::from(b[4]) << 16 | u32::from(b[5]) << 8 | u32::from(b[6]),
            max_framesize: u32::from(b[7]) << 16 | u32::from(b[8]) << 8 | u32::from(b[9]),
            sample_rate: u32::from(b[10]) << 12 | u32::from(b[11]) << 4 | u32::from(b[12]) >> 4,
            channels: (u32::from(b[12]) >> 1 & 7) + 1,
            bits_per_sample: ((u32::from(b[12]) & 1) << 4 | u32::from(b[13]) >> 4) + 1,
            total_samples: u64::from(b[13] & 0x0f) << 32
                | u64::from(b[14]) << 24
                | u64::from(b[15]) << 16
                | u64::from(b[16]) << 8
                | u64::from(b[17]),
            md5,
        }
    }

    /// Writes the 34-byte body of a stream info block. Fields wider than their place in the
    /// block are truncated; a total of 2^36 samples or more is written as 0 (unknown), as
    /// libFLAC does.
    pub fn to_bytes(&self) -> [u8; STREAMINFO_LENGTH] {
        let mut b = [0u8; STREAMINFO_LENGTH];
        let total = if self.total_samples >= 1 << 36 { 0 } else { self.total_samples };
        let ch = (self.channels - 1) & 7;
        let bps = (self.bits_per_sample - 1) & 31;
        b[0] = (self.min_blocksize >> 8) as u8;
        b[1] = self.min_blocksize as u8;
        b[2] = (self.max_blocksize >> 8) as u8;
        b[3] = self.max_blocksize as u8;
        b[4] = (self.min_framesize >> 16) as u8;
        b[5] = (self.min_framesize >> 8) as u8;
        b[6] = self.min_framesize as u8;
        b[7] = (self.max_framesize >> 16) as u8;
        b[8] = (self.max_framesize >> 8) as u8;
        b[9] = self.max_framesize as u8;
        b[10] = (self.sample_rate >> 12) as u8;
        b[11] = (self.sample_rate >> 4) as u8;
        b[12] = ((self.sample_rate & 0x0f) << 4) as u8 | (ch << 1) as u8 | (bps >> 4) as u8;
        b[13] = ((bps & 0x0f) << 4) as u8 | (total >> 32) as u8 & 0x0f;
        b[14] = (total >> 24) as u8;
        b[15] = (total >> 16) as u8;
        b[16] = (total >> 8) as u8;
        b[17] = total as u8;
        b[18..34].copy_from_slice(&self.md5);
        b
    }
}

/// One entry of a seek table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekPoint {
    /// First sample of the target frame, or [`SEEKPOINT_PLACEHOLDER`].
    pub sample_number: u64,
    /// Offset in bytes of the target frame's header from the first frame's header.
    pub stream_offset: u64,
    /// Number of samples in the target frame.
    pub frame_samples: u32,
}

/// The tags of a stream: a Vorbis comment block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VorbisComment {
    /// The encoder's vendor string.
    pub vendor: String,
    /// The comments, each `NAME=value`, in stream order. Text that is not valid UTF-8 is
    /// converted lossily when read.
    pub comments: Vec<String>,
}

impl VorbisComment {
    /// The value of the first comment with this field name, compared without regard to ASCII
    /// case as the Vorbis comment specification requires.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.comments.iter().find_map(|c| {
            let (n, v) = c.split_once('=')?;
            n.eq_ignore_ascii_case(name).then_some(v)
        })
    }
}

/// An embedded picture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Picture {
    /// The picture type as in ID3v2 APIC (3 is the front cover).
    pub picture_type: u32,
    pub mime_type: String,
    pub description: String,
    pub width: u32,
    pub height: u32,
    /// Colour depth in bits per pixel.
    pub depth: u32,
    /// Number of colours for indexed pictures, 0 otherwise.
    pub colors: u32,
    pub data: Vec<u8>,
}

/// A metadata block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetadataBlock {
    StreamInfo(StreamInfo),
    /// Padding of this many bytes.
    Padding(u32),
    Application { id: [u8; 4], data: Vec<u8> },
    SeekTable(Vec<SeekPoint>),
    VorbisComment(VorbisComment),
    /// A cue sheet, kept as the block's raw body.
    CueSheet(Vec<u8>),
    Picture(Picture),
    /// A block of a type this crate does not interpret, kept as its raw body.
    Other { block_type: u8, data: Vec<u8> },
}

impl MetadataBlock {
    /// The block type code this block is written with.
    pub fn block_type(&self) -> u8 {
        match self {
            MetadataBlock::StreamInfo(_) => BLOCK_STREAMINFO,
            MetadataBlock::Padding(_) => BLOCK_PADDING,
            MetadataBlock::Application { .. } => BLOCK_APPLICATION,
            MetadataBlock::SeekTable(_) => BLOCK_SEEKTABLE,
            MetadataBlock::VorbisComment(_) => BLOCK_VORBIS_COMMENT,
            MetadataBlock::CueSheet(_) => BLOCK_CUESHEET,
            MetadataBlock::Picture(_) => BLOCK_PICTURE,
            MetadataBlock::Other { block_type, .. } => *block_type,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_info_round_trip() {
        let si = StreamInfo {
            min_blocksize: 4096,
            max_blocksize: 4096,
            min_framesize: 14,
            max_framesize: 0x00ab_cdef,
            sample_rate: 96000,
            channels: 6,
            bits_per_sample: 24,
            total_samples: 0x0f_1234_5678,
            md5: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        };
        assert_eq!(StreamInfo::from_bytes(&si.to_bytes()), si);
        let widest = StreamInfo { sample_rate: MAX_SAMPLE_RATE, channels: 8, bits_per_sample: 32, ..si.clone() };
        assert_eq!(StreamInfo::from_bytes(&widest.to_bytes()), widest);
    }

    #[test]
    fn vorbis_comment_lookup_ignores_case() {
        let vc = VorbisComment { vendor: String::new(), comments: vec!["Title=A=B".into(), "ARTIST=x".into()] };
        assert_eq!(vc.get("TITLE"), Some("A=B"));
        assert_eq!(vc.get("artist"), Some("x"));
        assert_eq!(vc.get("album"), None);
    }
}
