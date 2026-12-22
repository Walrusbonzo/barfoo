// Ported from libFLAC (src/libFLAC/stream_encoder_framing.c: the frame header and the
// subframes; src/libFLAC/stream_encoder.c: add_subframe_).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Writing a frame's header and subframes to the bit writer.
//!
//! The functions return false where the C ones do: when a value does not fit its field.

use super::super::bitwriter::BitWriter;
use super::frame::{Signal, Subframe, SubframeType, SIGNAL_PREFIX};

const FRAME_HEADER_SYNC: u32 = 0x3ffe;
const FRAME_HEADER_SYNC_LEN: u32 = 14;
const FRAME_HEADER_RESERVED_LEN: u32 = 1;
const FRAME_HEADER_BLOCKING_STRATEGY_LEN: u32 = 1;
const FRAME_HEADER_BLOCK_SIZE_LEN: u32 = 4;
const FRAME_HEADER_SAMPLE_RATE_LEN: u32 = 4;
const FRAME_HEADER_CHANNEL_ASSIGNMENT_LEN: u32 = 4;
const FRAME_HEADER_BITS_PER_SAMPLE_LEN: u32 = 3;
const FRAME_HEADER_ZERO_PAD_LEN: u32 = 1;
const FRAME_HEADER_CRC_LEN: u32 = 8;

const ENTROPY_CODING_METHOD_TYPE_LEN: u32 = 2;
const PARTITIONED_RICE_ORDER_LEN: u32 = 4;
const PARTITIONED_RICE_PARAMETER_LEN: u32 = 4;
const PARTITIONED_RICE2_PARAMETER_LEN: u32 = 5;

const SUBFRAME_LPC_QLP_COEFF_PRECISION_LEN: u32 = 4;
const SUBFRAME_LPC_QLP_SHIFT_LEN: u32 = 5;
/// `FLAC__SUBFRAME_ZERO_PAD_LEN + FLAC__SUBFRAME_TYPE_LEN + FLAC__SUBFRAME_WASTED_BITS_FLAG_LEN`
const SUBFRAME_HEADER_LEN: u32 = 1 + 6 + 1;
const SUBFRAME_TYPE_CONSTANT_BYTE_ALIGNED_MASK: u32 = 0x00;
const SUBFRAME_TYPE_VERBATIM_BYTE_ALIGNED_MASK: u32 = 0x02;
const SUBFRAME_TYPE_FIXED_BYTE_ALIGNED_MASK: u32 = 0x10;
const SUBFRAME_TYPE_LPC_BYTE_ALIGNED_MASK: u32 = 0x40;

/// How the two channels of a stereo frame are stored (`FLAC__ChannelAssignment`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelAssignment {
    Independent,
    LeftSide,
    RightSide,
    MidSide,
}

/// What a frame header says (`FLAC__FrameHeader`, for a fixed block size stream).
pub struct FrameHeader {
    pub blocksize: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub channel_assignment: ChannelAssignment,
    pub bits_per_sample: u32,
    pub frame_number: u32,
}

/// `FLAC__frame_add_header`
#[must_use]
pub fn frame_add_header(header: &FrameHeader, bw: &mut BitWriter) -> bool {
    debug_assert!(bw.is_byte_aligned());

    if !bw.write_raw_uint32(FRAME_HEADER_SYNC, FRAME_HEADER_SYNC_LEN) {
        return false;
    }
    if !bw.write_raw_uint32(0, FRAME_HEADER_RESERVED_LEN) {
        return false;
    }
    // blocking strategy: 0 is a fixed block size, with the frame number in the header
    if !bw.write_raw_uint32(0, FRAME_HEADER_BLOCKING_STRATEGY_LEN) {
        return false;
    }

    let mut blocksize_hint = 0u32;
    let u = match header.blocksize {
        192 => 1,
        576 => 2,
        1152 => 3,
        2304 => 4,
        4608 => 5,
        256 => 8,
        512 => 9,
        1024 => 10,
        2048 => 11,
        4096 => 12,
        8192 => 13,
        16384 => 14,
        32768 => 15,
        _ => {
            blocksize_hint = if header.blocksize <= 0x100 { 6 } else { 7 };
            blocksize_hint
        }
    };
    if !bw.write_raw_uint32(u, FRAME_HEADER_BLOCK_SIZE_LEN) {
        return false;
    }

    let mut sample_rate_hint = 0u32;
    let u = match header.sample_rate {
        88200 => 1,
        176400 => 2,
        192000 => 3,
        8000 => 4,
        16000 => 5,
        22050 => 6,
        24000 => 7,
        32000 => 8,
        44100 => 9,
        48000 => 10,
        96000 => 11,
        _ => {
            if header.sample_rate <= 255000 && header.sample_rate % 1000 == 0 {
                sample_rate_hint = 12;
                12
            } else if header.sample_rate <= 655350 && header.sample_rate % 10 == 0 {
                sample_rate_hint = 14;
                14
            } else if header.sample_rate <= 0xffff {
                sample_rate_hint = 13;
                13
            } else {
                0
            }
        }
    };
    if !bw.write_raw_uint32(u, FRAME_HEADER_SAMPLE_RATE_LEN) {
        return false;
    }

    let u = match header.channel_assignment {
        ChannelAssignment::Independent => header.channels - 1,
        ChannelAssignment::LeftSide => 8,
        ChannelAssignment::RightSide => 9,
        ChannelAssignment::MidSide => 10,
    };
    if !bw.write_raw_uint32(u, FRAME_HEADER_CHANNEL_ASSIGNMENT_LEN) {
        return false;
    }

    let u = match header.bits_per_sample {
        8 => 1,
        12 => 2,
        16 => 4,
        20 => 5,
        24 => 6,
        32 => 7,
        _ => 0,
    };
    if !bw.write_raw_uint32(u, FRAME_HEADER_BITS_PER_SAMPLE_LEN) {
        return false;
    }

    if !bw.write_raw_uint32(0, FRAME_HEADER_ZERO_PAD_LEN) {
        return false;
    }

    if !bw.write_utf8_uint32(header.frame_number) {
        return false;
    }

    if blocksize_hint != 0 && !bw.write_raw_uint32(header.blocksize - 1, if blocksize_hint == 6 { 8 } else { 16 }) {
        return false;
    }

    match sample_rate_hint {
        12 => {
            if !bw.write_raw_uint32(header.sample_rate / 1000, 8) {
                return false;
            }
        }
        13 => {
            if !bw.write_raw_uint32(header.sample_rate, 16) {
                return false;
            }
        }
        14 => {
            if !bw.write_raw_uint32(header.sample_rate / 10, 16) {
                return false;
            }
        }
        _ => {}
    }

    // write the CRC
    let crc = bw.get_write_crc8();
    bw.write_raw_uint32(u32::from(crc), FRAME_HEADER_CRC_LEN)
}

/// The eight bits every subframe starts with, and the count of wasted bits if there are any.
fn subframe_header(type_mask: u32, wasted_bits: u32, bw: &mut BitWriter) -> bool {
    if !bw.write_raw_uint32(type_mask | u32::from(wasted_bits != 0), SUBFRAME_HEADER_LEN) {
        return false;
    }
    if wasted_bits != 0 {
        bw.write_unary_unsigned(wasted_bits - 1);
    }
    true
}

/// `add_subframe_`: writes one subframe. `residual` and `rice_parameters` are those of the
/// candidate; `signal` is the channel's buffer, which a verbatim subframe copies.
#[must_use]
pub fn add_subframe(
    blocksize: u32,
    subframe_bps: u32,
    subframe: &Subframe,
    residual: &[i32],
    rice_parameters: &[u32],
    signal: Signal<'_>,
    bw: &mut BitWriter,
) -> bool {
    let wasted_bits = subframe.wasted_bits;
    match subframe.kind {
        SubframeType::Constant => {
            // FLAC__subframe_add_constant
            subframe_header(SUBFRAME_TYPE_CONSTANT_BYTE_ALIGNED_MASK, wasted_bits, bw)
                && bw.write_raw_int64(subframe.constant, subframe_bps)
        }
        SubframeType::Fixed => {
            // FLAC__subframe_add_fixed
            if !subframe_header(SUBFRAME_TYPE_FIXED_BYTE_ALIGNED_MASK | (subframe.order << 1), wasted_bits, bw) {
                return false;
            }
            for &w in &subframe.warmup[..subframe.order as usize] {
                if !bw.write_raw_int64(w, subframe_bps) {
                    return false;
                }
            }
            add_entropy_coding_method(bw, subframe)
                && add_residual_partitioned_rice(
                    bw,
                    residual,
                    blocksize - subframe.order,
                    subframe.order,
                    rice_parameters,
                    subframe.partition_order,
                    subframe.rice2,
                )
        }
        SubframeType::Lpc => {
            // FLAC__subframe_add_lpc
            if !subframe_header(SUBFRAME_TYPE_LPC_BYTE_ALIGNED_MASK | ((subframe.order - 1) << 1), wasted_bits, bw) {
                return false;
            }
            for &w in &subframe.warmup[..subframe.order as usize] {
                if !bw.write_raw_int64(w, subframe_bps) {
                    return false;
                }
            }
            if !bw.write_raw_uint32(subframe.qlp_coeff_precision - 1, SUBFRAME_LPC_QLP_COEFF_PRECISION_LEN) {
                return false;
            }
            bw.write_raw_int32(subframe.quantization_level, SUBFRAME_LPC_QLP_SHIFT_LEN);
            for &q in &subframe.qlp_coeff[..subframe.order as usize] {
                bw.write_raw_int32(q, subframe.qlp_coeff_precision);
            }
            add_entropy_coding_method(bw, subframe)
                && add_residual_partitioned_rice(
                    bw,
                    residual,
                    blocksize - subframe.order,
                    subframe.order,
                    rice_parameters,
                    subframe.partition_order,
                    subframe.rice2,
                )
        }
        SubframeType::Verbatim => {
            // FLAC__subframe_add_verbatim
            if !subframe_header(SUBFRAME_TYPE_VERBATIM_BYTE_ALIGNED_MASK, wasted_bits, bw) {
                return false;
            }
            let n = blocksize as usize;
            match signal {
                Signal::Narrow(signal) => {
                    for &v in &signal[SIGNAL_PREFIX..SIGNAL_PREFIX + n] {
                        bw.write_raw_int32(v, subframe_bps);
                    }
                }
                Signal::Wide(signal) => {
                    for &v in &signal[SIGNAL_PREFIX..SIGNAL_PREFIX + n] {
                        if !bw.write_raw_int64(v, subframe_bps) {
                            return false;
                        }
                    }
                }
            }
            true
        }
    }
}

/// `add_entropy_coding_method_`
fn add_entropy_coding_method(bw: &mut BitWriter, subframe: &Subframe) -> bool {
    bw.write_raw_uint32(u32::from(subframe.rice2), ENTROPY_CODING_METHOD_TYPE_LEN)
        && bw.write_raw_uint32(subframe.partition_order, PARTITIONED_RICE_ORDER_LEN)
}

/// `add_residual_partitioned_rice_`, without escaped partitions: the reference encoder never
/// produces them (its escape coding is compiled in only for fuzzing).
fn add_residual_partitioned_rice(
    bw: &mut BitWriter,
    residual: &[i32],
    residual_samples: u32,
    predictor_order: u32,
    rice_parameters: &[u32],
    partition_order: u32,
    is_extended: bool,
) -> bool {
    let plen = if is_extended { PARTITIONED_RICE2_PARAMETER_LEN } else { PARTITIONED_RICE_PARAMETER_LEN };

    if partition_order == 0 {
        if !bw.write_raw_uint32(rice_parameters[0], plen) {
            return false;
        }
        bw.write_rice_signed_block(&residual[..residual_samples as usize], rice_parameters[0]);
        true
    } else {
        let mut k = 0usize;
        let mut k_last = 0usize;
        let default_partition_samples = (residual_samples + predictor_order) >> partition_order;
        for i in 0..1usize << partition_order {
            let mut partition_samples = default_partition_samples;
            if i == 0 {
                partition_samples -= predictor_order;
            }
            k += partition_samples as usize;
            if !bw.write_raw_uint32(rice_parameters[i], plen) {
                return false;
            }
            bw.write_rice_signed_block(&residual[k_last..k], rice_parameters[i]);
            k_last = k;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(blocksize: u32, sample_rate: u32, bits_per_sample: u32, frame_number: u32) -> Vec<u8> {
        let mut bw = BitWriter::new();
        let h = FrameHeader {
            blocksize,
            sample_rate,
            channels: 2,
            channel_assignment: ChannelAssignment::Independent,
            bits_per_sample,
            frame_number,
        };
        assert!(frame_add_header(&h, &mut bw));
        bw.bytes().to_vec()
    }

    #[test]
    fn common_header() {
        let h = header(4096, 44100, 16, 0);
        // sync and fixed blocking; block size 1100, rate 1001; stereo, 16 bits; frame 0; CRC
        assert_eq!(&h[..5], &[0xff, 0xf8, 0xc9, 0x18, 0x00]);
        assert_eq!(h.len(), 6);
        assert_eq!(h[5], super::super::super::crc::crc8(&h[..5]));
    }

    #[test]
    fn hints() {
        // block size 4777 needs 16 bits; 44100 has a code
        let h = header(4777, 44100, 24, 1);
        assert_eq!(&h[..7], &[0xff, 0xf8, 0x79, 0x1c, 0x01, 0x12, 0xa8]);
        // block size 100 fits 8 bits; 11025 Hz is written in Hz
        let h = header(100, 11025, 8, 0x80);
        assert_eq!(&h[..9], &[0xff, 0xf8, 0x6d, 0x12, 0xc2, 0x80, 99, 0x2b, 0x11]);
        // 37000 Hz is a whole number of kHz; 12 bits per sample
        let h = header(256, 37000, 12, 0);
        assert_eq!(&h[..6], &[0xff, 0xf8, 0x8c, 0x14, 0x00, 37]);
        // 352800 Hz is written in tens of Hz; 20 bits per sample
        let h = header(256, 352800, 20, 0);
        assert_eq!(&h[..7], &[0xff, 0xf8, 0x8e, 0x1a, 0x00, 0x89, 0xd0]);
        // a rate that only the stream info can hold, and a sample size with no code
        let h = header(256, 1_000_001, 17, 0);
        assert_eq!(&h[..5], &[0xff, 0xf8, 0x80, 0x10, 0x00]);
    }

    #[test]
    fn channel_assignments() {
        for (ca, channels, code) in [
            (ChannelAssignment::Independent, 1, 0),
            (ChannelAssignment::Independent, 8, 7),
            (ChannelAssignment::LeftSide, 2, 8),
            (ChannelAssignment::RightSide, 2, 9),
            (ChannelAssignment::MidSide, 2, 10),
        ] {
            let mut bw = BitWriter::new();
            let h = FrameHeader {
                blocksize: 4096,
                sample_rate: 48000,
                channels,
                channel_assignment: ca,
                bits_per_sample: 16,
                frame_number: 0,
            };
            assert!(frame_add_header(&h, &mut bw));
            assert_eq!(bw.bytes()[3] >> 4, code);
        }
    }
}
