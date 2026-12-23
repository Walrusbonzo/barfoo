// Ported from libFLAC (src/libFLAC/stream_encoder.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The FLAC encoder.
//!
//! ```ignore
//! // (not compiled as a test: the path to these items depends on where this source lives)
//! use crate::flac::encoder::{Config, Encoder};
//!
//! let file = std::fs::File::create("out.flac")?;
//! let mut config = Config::new(44100, 2, 16);
//! config.tags.push("TITLE=Example".into());
//! let mut encoder = Encoder::new_seekable(file, config)?;
//! let samples: Vec<i32> = vec![0; 2 * 44100]; // interleaved: left, right, left, right...
//! encoder.write_interleaved(&samples)?;
//! encoder.finish()?;
//! ```
//!
//! This is a port of libFLAC's single-threaded encoder and makes the same decisions: for the
//! same samples and settings it writes the same bytes as the reference encoder built with
//! strict floating point, apart from the vendor string (see [`Config::vendor`]). Compression
//! levels 0 to 8 are libFLAC's.
//!
//! Not ported: multithreaded encoding, Ogg FLAC, the built-in verify decoder, and escaped
//! Rice partitions (which libFLAC itself never writes outside its fuzzing builds).
//!
//! The routines the time goes into (autocorrelation, the predictors' residuals and estimates,
//! Rice coding) are reached through a table, `frame::Kernels`, filled when the encoder is
//! created: with portable code, or on an x86-64 processor that has AVX2 with the versions in
//! `x86.rs`, found at run time, or on a 64-bit ARM processor with those in `arm.rs`. All write
//! the same bytes; [`Config::portable_code_only`] keeps to the portable ones.

mod apodization;
mod frame;
mod framing;
#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "x86_64")]
mod x86;

use std::io::{self, Seek, SeekFrom, Write};

use super::bitwriter::BitWriter;
use super::error::{Error, Result};
use super::format::{
    MetadataBlock, Picture, SeekPoint, StreamInfo, VorbisComment, BLOCK_SEEKTABLE, MAX_BITS_PER_SAMPLE, MAX_BLOCK_SIZE,
    MAX_CHANNELS, MAX_LPC_ORDER, MAX_QLP_COEFF_PRECISION, MAX_SAMPLE_RATE, MIN_BITS_PER_SAMPLE, MIN_BLOCK_SIZE,
    MIN_QLP_COEFF_PRECISION, SEEKPOINT_PLACEHOLDER, STREAM_MARKER, SUBSET_MAX_BLOCK_SIZE_48000HZ,
    SUBSET_MAX_LPC_ORDER_48000HZ, SUBSET_MAX_RICE_PARTITION_ORDER,
};
use super::md5::Md5;
use super::metadata_write;
use frame::{Buffers, Kernels, Settings, Shared, OVERREAD, SIGNAL_PREFIX};

/// The vendor string written when [`Config::vendor`] is not set.
pub const VENDOR_STRING: &str = "barfoo (Rust port of reference libFLAC 1.5.0)";

/// What one compression level sets (`compression_levels_` in stream_encoder.c).
struct CompressionLevel {
    do_mid_side_stereo: bool,
    loose_mid_side_stereo: bool,
    max_lpc_order: u32,
    max_residual_partition_order: u32,
    apodization: &'static str,
}

const fn level(
    do_mid_side_stereo: bool,
    loose_mid_side_stereo: bool,
    max_lpc_order: u32,
    max_residual_partition_order: u32,
    apodization: &'static str,
) -> CompressionLevel {
    CompressionLevel { do_mid_side_stereo, loose_mid_side_stereo, max_lpc_order, max_residual_partition_order, apodization }
}

/// The settings the levels do not vary are the same for all: QLP precision chosen by the
/// encoder, no precision search, no exhaustive model search, minimum partition order 0.
const COMPRESSION_LEVELS: [CompressionLevel; 9] = [
    level(false, false, 0, 3, "tukey(5e-1)"),
    level(true, true, 0, 3, "tukey(5e-1)"),
    level(true, false, 0, 3, "tukey(5e-1)"),
    level(false, false, 6, 4, "tukey(5e-1)"),
    level(true, true, 8, 4, "tukey(5e-1)"),
    level(true, false, 8, 5, "tukey(5e-1)"),
    level(true, false, 8, 6, "subdivide_tukey(2)"),
    level(true, false, 12, 6, "subdivide_tukey(2)"),
    level(true, false, 12, 6, "subdivide_tukey(3)"),
];

/// How to encode a stream.
///
/// `sample_rate`, `channels` and `bits_per_sample` describe the audio. `level` chooses the
/// trade between speed and size; the fields from `block_size` on override single settings of
/// the level and are `None` (use the level's value) by default, mirroring libFLAC's setters.
#[derive(Clone, Debug)]
pub struct Config {
    /// Sample rate in Hz, at most 1 048 575.
    pub sample_rate: u32,
    /// Number of channels, 1 to 8.
    pub channels: u32,
    /// Bits per sample, 4 to 32.
    pub bits_per_sample: u32,
    /// Compression level, 0 (fastest) to 8 (smallest), default 5: the same settings as
    /// libFLAC's levels. Values above 8 mean 8.
    pub level: u32,
    /// The number of samples per channel that will be written, if known in advance. It goes
    /// into the stream info up front, which is all a stream that cannot be rewound gets; it is
    /// also needed for a seek table. On a seekable output the true total replaces it at the
    /// end.
    pub total_samples: Option<u64>,
    /// Vorbis comments, each `NAME=value`. The name is printable ASCII without `=`.
    pub tags: Vec<String>,
    /// The speaker positions of the channels as a `WAVEFORMATEXTENSIBLE` channel mask. Written
    /// as the tag `WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x....` after `tags`, as the `flac`
    /// program does.
    pub channel_mask: Option<u32>,
    /// Pictures to embed.
    pub pictures: Vec<Picture>,
    /// Bytes of padding to leave after the other metadata, for tags to be edited in place
    /// later. `None` or 0 writes no padding block.
    pub padding: Option<u32>,
    /// Put a seek point every this many samples. Used only by
    /// [`Encoder::new_seekable`] and only when `total_samples` is set, since the table has to
    /// be laid out before the audio and filled in afterwards. (The `flac` program's default is
    /// one point every ten seconds.) At most 32768 points are made; beyond that the interval
    /// is widened.
    pub seek_point_interval: Option<u64>,
    /// The vendor string in the Vorbis comment block. Default: [`VENDOR_STRING`]. Tests set
    /// this to the reference encoder's string to compare whole files.
    pub vendor: Option<String>,

    /// Block size in samples, 16 to 65535. Default: 1152 when the maximum LPC order is 0,
    /// otherwise 4096.
    pub block_size: Option<u32>,
    /// Maximum LPC order, 0 to 32. 0 means fixed predictors only.
    pub max_lpc_order: Option<u32>,
    /// Precision in bits of the quantised predictor coefficients, 5 to 15, or 0 to let the
    /// encoder choose from the sample size and block size.
    pub qlp_coeff_precision: Option<u32>,
    /// Try every coefficient precision (slow).
    pub qlp_coeff_precision_search: Option<bool>,
    /// The windows to try before linear prediction: libFLAC's apodization specification, a
    /// list separated by `;`, for example `tukey(0.5);partial_tukey(2)`. Unknown functions
    /// are skipped, as in libFLAC.
    pub apodization: Option<String>,
    /// Try mid-side coding of stereo (ignored unless there are two channels).
    pub mid_side: Option<bool>,
    /// With `mid_side`: choose between left-right and mid-side by a quick estimate instead of
    /// encoding both ways.
    pub loose_mid_side: Option<bool>,
    /// Try every predictor order instead of the estimated best one (slow).
    pub exhaustive_model_search: Option<bool>,
    /// Minimum Rice partition order, 0 to 15.
    pub min_residual_partition_order: Option<u32>,
    /// Maximum Rice partition order, 0 to 15.
    pub max_residual_partition_order: Option<u32>,

    /// Refuse settings outside the FLAC "subset" that every decoder is expected to play
    /// (default true, as in libFLAC). Outside it are, for example, sample sizes other than 8,
    /// 12, 16, 20, 24 and 32 bits, block sizes above 4608 at 48 kHz or less, and LPC orders
    /// above 12 at 48 kHz or less. Set to false to allow them (`flac --lax`).
    pub streamable_subset: bool,
    /// Do not let a frame consist of constant subframes only, so that the bit rate never drops
    /// below one bit per sample (for internet radio).
    pub limit_min_bitrate: bool,
    /// Compute the MD5 of the audio and store it in the stream info (default true). It can
    /// only be stored on a seekable output, so on others it is not computed at all.
    pub md5: bool,
    /// Use only the code written for the processor family's baseline instruction set, not the
    /// versions for newer processors that are otherwise chosen at run time (default false).
    /// The stream is the same bytes either way; this is for testing that, and for timing.
    pub portable_code_only: bool,
}

impl Config {
    /// Level 5 with no tags, pictures, padding or seek table.
    pub fn new(sample_rate: u32, channels: u32, bits_per_sample: u32) -> Config {
        Config {
            sample_rate,
            channels,
            bits_per_sample,
            level: 5,
            total_samples: None,
            tags: Vec::new(),
            channel_mask: None,
            pictures: Vec::new(),
            padding: None,
            seek_point_interval: None,
            vendor: None,
            block_size: None,
            max_lpc_order: None,
            qlp_coeff_precision: None,
            qlp_coeff_precision_search: None,
            apodization: None,
            mid_side: None,
            loose_mid_side: None,
            exhaustive_model_search: None,
            min_residual_partition_order: None,
            max_residual_partition_order: None,
            streamable_subset: true,
            limit_min_bitrate: false,
            md5: true,
            portable_code_only: false,
        }
    }
}

impl Default for Config {
    /// 44.1 kHz, stereo, 16 bits, as libFLAC's defaults.
    fn default() -> Config {
        Config::new(44100, 2, 16)
    }
}

/// What `finish` needs to complete the metadata of a seekable stream.
struct MetadataUpdate<'a> {
    /// Position of the stream's first byte in the output.
    stream_start: u64,
    /// Offset of the stream info block's header from the start of the stream.
    streaminfo_offset: u64,
    streaminfo: &'a StreamInfo,
    /// Offset of the seek table block's header, 0 if there is none.
    seektable_offset: u64,
    seek_table: &'a [SeekPoint],
    /// Length of the stream.
    stream_end: u64,
}

/// Encodes one FLAC stream to a writer. See the [module documentation](self).
///
/// Samples go in with [`write_interleaved`](Encoder::write_interleaved); [`finish`](Encoder::finish)
/// must be called at the end, or the last block is lost. After any error the encoder refuses
/// further work.
pub struct Encoder<W: Write> {
    writer: W,
    /// Set for a seekable output: completes the stream info and the seek table at the end.
    update_metadata: Option<fn(&mut W, &MetadataUpdate<'_>) -> io::Result<()>>,
    shared: Shared,
    bufs: Buffers,
    /// the current frame being worked on
    frame: BitWriter,
    /// The largest block the buffers were made for.
    input_capacity: u32,
    /// Samples of the next block already in the buffers.
    current_sample_number: u32,
    current_frame_number: u32,
    /// scratchpad for STREAMINFO as it is built
    streaminfo: StreamInfo,
    md5: Option<Md5>,
    /// The block as the bytes the MD5 is taken over.
    md5_buf: Vec<u8>,
    seek_table: Vec<SeekPoint>,
    first_seekpoint_to_check: usize,
    stream_start: u64,
    streaminfo_offset: u64,
    seektable_offset: u64,
    audio_offset: u64,
    bytes_written: u64,
    samples_written: u64,
    sample_min: i32,
    sample_max: i32,
    failed: bool,
}

impl<W: Write> Encoder<W> {
    /// Starts a stream on an output that cannot be rewound (a pipe, a socket). The stream
    /// info is written once, at the start: it carries `config.total_samples` if given, but no
    /// frame sizes and no MD5, and there is no seek table. Players cope with all of that.
    ///
    /// The stream header and metadata are written before this returns.
    pub fn new(writer: W, config: Config) -> Result<Self> {
        Self::init(writer, config, None, 0)
    }

    fn init(
        writer: W,
        config: Config,
        update_metadata: Option<fn(&mut W, &MetadataUpdate<'_>) -> io::Result<()>>,
        stream_start: u64,
    ) -> Result<Self> {
        let seekable = update_metadata.is_some();

        // FLAC__stream_encoder_set_compression_level, then the caller's overrides
        let preset = &COMPRESSION_LEVELS[config.level.min(8) as usize];
        let mut do_mid_side_stereo = config.mid_side.unwrap_or(preset.do_mid_side_stereo);
        let mut loose_mid_side_stereo = config.loose_mid_side.unwrap_or(preset.loose_mid_side_stereo);
        let max_lpc_order = config.max_lpc_order.unwrap_or(preset.max_lpc_order);
        let mut qlp_coeff_precision = config.qlp_coeff_precision.unwrap_or(0);
        let do_qlp_coeff_prec_search = config.qlp_coeff_precision_search.unwrap_or(false);
        let do_exhaustive_model_search = config.exhaustive_model_search.unwrap_or(false);
        let mut min_residual_partition_order = config.min_residual_partition_order.unwrap_or(0);
        let mut max_residual_partition_order =
            config.max_residual_partition_order.unwrap_or(preset.max_residual_partition_order);
        let apodizations = apodization::parse_apodization(config.apodization.as_deref().unwrap_or(preset.apodization));
        let mut blocksize = config.block_size.unwrap_or(0);

        // init_stream_internal_
        let channels = config.channels;
        let bits_per_sample = config.bits_per_sample;
        let sample_rate = config.sample_rate;

        if channels == 0 || channels > MAX_CHANNELS {
            return Err(Error::Encode("invalid number of channels (must be 1 to 8)"));
        }

        if channels != 2 {
            do_mid_side_stereo = false;
            loose_mid_side_stereo = false;
        } else if !do_mid_side_stereo {
            loose_mid_side_stereo = false;
        }

        if !(MIN_BITS_PER_SAMPLE..=MAX_BITS_PER_SAMPLE).contains(&bits_per_sample) {
            return Err(Error::Encode("invalid bits per sample (must be 4 to 32)"));
        }

        if sample_rate > MAX_SAMPLE_RATE {
            return Err(Error::Encode("invalid sample rate (must be at most 1048575 Hz)"));
        }

        if blocksize == 0 {
            blocksize = if max_lpc_order == 0 { 1152 } else { 4096 };
        }

        if !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&blocksize) {
            return Err(Error::Encode("invalid block size (must be 16 to 65535)"));
        }

        if max_lpc_order > MAX_LPC_ORDER {
            return Err(Error::Encode("invalid maximum LPC order (must be at most 32)"));
        }

        if blocksize < max_lpc_order {
            return Err(Error::Encode("block size too small for the maximum LPC order"));
        }

        if qlp_coeff_precision == 0 {
            if bits_per_sample < 16 {
                // @@@ need some data about how to set this here w.r.t. blocksize and sample rate
                // @@@ until then we'll make a guess
                qlp_coeff_precision = MIN_QLP_COEFF_PRECISION.max(2 + bits_per_sample / 2);
            } else if bits_per_sample == 16 {
                qlp_coeff_precision = match blocksize {
                    0..=192 => 7,
                    193..=384 => 8,
                    385..=576 => 9,
                    577..=1152 => 10,
                    1153..=2304 => 11,
                    2305..=4608 => 12,
                    _ => 13,
                };
            } else {
                qlp_coeff_precision = match blocksize {
                    0..=384 => MAX_QLP_COEFF_PRECISION - 2,
                    385..=1152 => MAX_QLP_COEFF_PRECISION - 1,
                    _ => MAX_QLP_COEFF_PRECISION,
                };
            }
        } else if !(MIN_QLP_COEFF_PRECISION..=MAX_QLP_COEFF_PRECISION).contains(&qlp_coeff_precision) {
            return Err(Error::Encode("invalid QLP coefficient precision (must be 0 or 5 to 15)"));
        }

        if config.streamable_subset {
            const NOT_STREAMABLE: Error = Error::Encode(
                "the settings are outside the FLAC subset (set Config::streamable_subset to false to allow them)",
            );
            if !format_blocksize_is_subset(blocksize, sample_rate) {
                return Err(NOT_STREAMABLE);
            }
            if !format_sample_rate_is_subset(sample_rate) {
                return Err(NOT_STREAMABLE);
            }
            if !matches!(bits_per_sample, 8 | 12 | 16 | 20 | 24 | 32) {
                return Err(NOT_STREAMABLE);
            }
            if max_residual_partition_order > SUBSET_MAX_RICE_PARTITION_ORDER {
                return Err(NOT_STREAMABLE);
            }
            if sample_rate <= 48000
                && (blocksize > SUBSET_MAX_BLOCK_SIZE_48000HZ || max_lpc_order > SUBSET_MAX_LPC_ORDER_48000HZ)
            {
                return Err(NOT_STREAMABLE);
            }
        }

        if max_residual_partition_order > frame::MAX_RICE_PARTITION_ORDER {
            max_residual_partition_order = frame::MAX_RICE_PARTITION_ORDER;
        }
        if min_residual_partition_order >= max_residual_partition_order {
            min_residual_partition_order = max_residual_partition_order;
        }

        // The metadata, in the order the flac program gives its blocks to libFLAC: seek table,
        // Vorbis comment, pictures, padding.
        let total_samples_estimate = config.total_samples.unwrap_or(0).min((1u64 << 36) - 1);
        let mut seek_table: Vec<SeekPoint> = Vec::new();
        if seekable {
            if let Some(interval) = config.seek_point_interval {
                if !metadata_write::seektable_template_append_spaced_points_by_samples(
                    &mut seek_table,
                    interval,
                    total_samples_estimate,
                ) {
                    return Err(Error::Encode("too many seek points"));
                }
            }
        }

        let mut comments = Vec::with_capacity(config.tags.len() + 1);
        for tag in config.tags {
            if !metadata_write::vorbiscomment_entry_is_legal(tag.as_bytes()) {
                return Err(Error::Encode(
                    "invalid tag: it must be NAME=value with a name of printable ASCII and no U+FFFE or U+FFFF in the value",
                ));
            }
            comments.push(tag);
        }
        if let Some(mask) = config.channel_mask {
            comments.push(format!("WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x{mask:04X}"));
        }

        let mut metadata: Vec<MetadataBlock> = Vec::new();
        if !seek_table.is_empty() {
            metadata.push(MetadataBlock::SeekTable(seek_table.clone()));
        }
        metadata.push(MetadataBlock::VorbisComment(VorbisComment {
            vendor: config.vendor.unwrap_or_else(|| VENDOR_STRING.to_string()),
            comments,
        }));
        metadata.extend(config.pictures.into_iter().map(MetadataBlock::Picture));
        if let Some(padding) = config.padding {
            if padding > 0 {
                metadata.push(MetadataBlock::Padding(padding));
            }
        }

        // validate metadata
        let mut metadata_picture_has_type1 = false;
        let mut metadata_picture_has_type2 = false;
        for m in &metadata {
            match m {
                MetadataBlock::SeekTable(points) => {
                    if !metadata_write::seektable_is_legal(points) {
                        return Err(Error::Encode("invalid seek table"));
                    }
                }
                MetadataBlock::Picture(picture) => {
                    metadata_write::picture_is_legal(picture).map_err(Error::Encode)?;
                    if picture.picture_type == 1 {
                        // FLAC__STREAM_METADATA_PICTURE_TYPE_FILE_ICON_STANDARD
                        if metadata_picture_has_type1 {
                            return Err(Error::Encode("there may be only one picture of type 1 (32x32 file icon)"));
                        }
                        metadata_picture_has_type1 = true;
                        // standard icon must be 32x32 pixel PNG
                        if (picture.mime_type != "image/png" && picture.mime_type != "-->")
                            || picture.width != 32
                            || picture.height != 32
                        {
                            return Err(Error::Encode("a picture of type 1 must be a 32x32 pixel PNG"));
                        }
                    } else if picture.picture_type == 2 {
                        // FLAC__STREAM_METADATA_PICTURE_TYPE_FILE_ICON
                        if metadata_picture_has_type2 {
                            return Err(Error::Encode("there may be only one picture of type 2 (file icon)"));
                        }
                        metadata_picture_has_type2 = true;
                    }
                }
                _ => {}
            }
        }

        let settings = Settings {
            channels,
            bits_per_sample,
            sample_rate,
            blocksize,
            do_mid_side_stereo,
            loose_mid_side_stereo,
            max_lpc_order,
            qlp_coeff_precision,
            do_qlp_coeff_prec_search,
            do_exhaustive_model_search,
            min_residual_partition_order,
            max_residual_partition_order,
            limit_min_bitrate: config.limit_min_bitrate,
            apodizations,
        };

        let bufs = Buffers::new(&settings);
        let window =
            settings.apodizations.iter().map(|_| vec![0.0f32; if max_lpc_order > 0 { blocksize as usize } else { 0 }]);
        let window = window.collect();
        let shared = Shared {
            k: Kernels::new(max_lpc_order, config.portable_code_only),
            window,
            autocorrelation_tasks: Vec::new(),
            s: settings,
        };

        let mut frame = BitWriter::new();
        frame.set_rice_kernel(shared.k.write_rice);

        let mut encoder = Encoder {
            writer,
            update_metadata,
            shared,
            bufs,
            frame,
            input_capacity: blocksize,
            current_sample_number: 0,
            current_frame_number: 0,
            streaminfo: StreamInfo {
                min_blocksize: blocksize, // this encoder uses the same blocksize for the whole stream
                max_blocksize: blocksize,
                min_framesize: 0, // we don't know this yet; have to fill it in later
                max_framesize: 0,
                sample_rate,
                channels,
                bits_per_sample,
                total_samples: total_samples_estimate, // we will replace this later with the real total
                md5: [0; 16],                          // we don't know this yet; have to fill it in later
            },
            // On an output that cannot be rewound the sum could not be stored.
            md5: (config.md5 && seekable).then(Md5::new),
            md5_buf: Vec::new(),
            seek_table,
            first_seekpoint_to_check: 0,
            stream_start,
            streaminfo_offset: 0,
            seektable_offset: 0,
            audio_offset: 0,
            bytes_written: 0,
            samples_written: 0,
            sample_min: i32::MIN >> (32 - bits_per_sample),
            sample_max: i32::MAX >> (32 - bits_per_sample),
            failed: false,
        };
        encoder.resize_buffers(blocksize);

        // write the stream header, the STREAMINFO block and the other metadata blocks
        let mut header = Vec::new();
        header.extend_from_slice(&STREAM_MARKER);
        encoder.streaminfo_offset = header.len() as u64;
        metadata_write::add_metadata_block(&MetadataBlock::StreamInfo(encoder.streaminfo.clone()), false, &mut header)?;
        let last = metadata.len() - 1;
        for (i, m) in metadata.iter().enumerate() {
            if m.block_type() == BLOCK_SEEKTABLE && encoder.seektable_offset == 0 {
                encoder.seektable_offset = header.len() as u64;
            }
            metadata_write::add_metadata_block(m, i == last, &mut header)?;
        }
        encoder.writer.write_all(&header)?;
        encoder.bytes_written = header.len() as u64;
        // now that all the metadata is written, we save the stream offset
        encoder.audio_offset = encoder.bytes_written;

        // Now that the STREAMINFO block is written, we can init this to an
        // absurdly-high value...
        encoder.streaminfo.min_framesize = (1u32 << 24) - 1;
        // ... and clear this to 0
        encoder.streaminfo.total_samples = 0;

        Ok(encoder)
    }

    /// `resize_buffers_`, less the allocation (the buffers are made once, for the configured
    /// block size, and the only other size is that of a shorter last block): computes the
    /// windows for a block size.
    fn resize_buffers(&mut self, new_blocksize: u32) {
        debug_assert!(new_blocksize > 0 && new_blocksize <= self.input_capacity);
        let s = &self.shared.s;
        // now adjust the windows if the blocksize has changed
        if s.max_lpc_order > 0 && new_blocksize > 1 {
            for (apodization, window) in s.apodizations.iter().zip(self.shared.window.iter_mut()) {
                apodization.fill(&mut window[..new_blocksize as usize]);
            }
        }
        // (C switches to its plain autocorrelation routine for a block of 32 samples or fewer,
        // because not all of its others cope with a lag above the length. The ones here do.)
        self.shared.autocorrelation_tasks = if s.max_lpc_order > 0 {
            frame::autocorrelation_tasks(&s.apodizations, new_blocksize)
        } else {
            Vec::new()
        };
    }

    /// Encodes samples given interleaved (for stereo: left, right, left, right...) and
    /// right-justified: a 16-bit sample is a value from -32768 to 32767. Any number of whole
    /// frames may be given at a time (the length must be a multiple of the channel count).
    ///
    /// A sample outside the range of the configured bits per sample is an error.
    pub fn write_interleaved(&mut self, samples: &[i32]) -> Result<()> {
        self.process_interleaved(samples, 0)
    }

    /// As [`write_interleaved`](Encoder::write_interleaved) for samples that are left-justified
    /// in the `i32`: a 16-bit sample is in the top 16 bits. The bits below are dropped.
    pub fn write_interleaved_left_justified(&mut self, samples: &[i32]) -> Result<()> {
        let shift = 32 - self.shared.s.bits_per_sample;
        self.process_interleaved(samples, shift)
    }

    /// `FLAC__stream_encoder_process_interleaved`
    fn process_interleaved(&mut self, samples: &[i32], shift: u32) -> Result<()> {
        if self.failed {
            return Err(Error::Encode("the encoder has failed and cannot continue"));
        }
        let channels = self.shared.s.channels as usize;
        if samples.len() % channels != 0 {
            return Err(Error::Encode("the samples are not a whole number of frames"));
        }
        let blocksize = self.shared.s.blocksize as usize;
        let (sample_min, sample_max) = (self.sample_min, self.sample_max);
        let mut rest = samples;

        while !rest.is_empty() {
            // "i <= blocksize" to overread 1 sample; see comment in OVERREAD_ decl
            let current = self.current_sample_number as usize;
            let n = (blocksize + OVERREAD - current).min(rest.len() / channels);
            let (chunk, tail) = rest.split_at(n * channels);
            rest = tail;

            // The copy into the channels' buffers, and the range of the samples. (If that is
            // wrong the encoder has failed, and what is in the buffers doesn't matter.)
            let at = SIGNAL_PREFIX + current;
            let sample_range = self.shared.k.sample_range;
            let (smallest, largest) = match &mut self.bufs.integer_signal[..] {
                [signal] => {
                    for (d, &v) in signal[at..at + n].iter_mut().zip(chunk) {
                        *d = v >> shift;
                    }
                    sample_range(chunk, shift)
                }
                [left, right] => {
                    (self.shared.k.deinterleave_stereo)(chunk, shift, &mut left[at..at + n], &mut right[at..at + n])
                }
                signals => {
                    frame::deinterleave(chunk, shift, signals, at);
                    sample_range(chunk, shift)
                }
            };
            if smallest < sample_min || largest > sample_max {
                self.failed = true;
                return Err(Error::Encode("a sample is outside the range of the configured bits per sample"));
            }
            self.current_sample_number += n as u32;

            // we only process if we have a full block + 1 extra sample; final block is always handled by FLAC__stream_encoder_finish()
            if self.current_sample_number as usize > blocksize {
                self.process_frame()?;
                // move unprocessed overread samples to beginnings of arrays
                for signal in self.bufs.integer_signal.iter_mut() {
                    signal[SIGNAL_PREFIX] = signal[SIGNAL_PREFIX + blocksize];
                }
                self.current_sample_number = 1;
            }
        }
        Ok(())
    }

    /// `process_frame_`: encodes the block in the buffers and writes the frame.
    fn process_frame(&mut self) -> Result<()> {
        let result = self.process_frame_inner();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn process_frame_inner(&mut self) -> Result<()> {
        const FRAMING_ERROR: Error = Error::Encode("framing error: a value does not fit the frame format");
        let blocksize = self.shared.s.blocksize;

        // Accumulate raw signal to the MD5 signature
        //
        // (C hashes the block here. This packs its bytes here, before the encoding changes
        // the buffers, and leaves the hashing to be done during the encoding where a kernel
        // can fit it in; what is left over is hashed when `hashing` is dropped.)
        let mut hashing = match &mut self.md5 {
            Some(md5) => {
                let bytes_per_sample = (self.shared.s.bits_per_sample as usize + 7) / 8;
                let len =
                    pack_for_md5(&self.bufs.integer_signal, blocksize as usize, bytes_per_sample, &mut self.md5_buf);
                Some(md5.defer(&self.md5_buf[..len]))
            }
            None => None,
        };

        // Process the frame header and subframes into the frame bitbuffer
        self.frame.clear();
        let framed = frame::process_subframes(
            &self.shared,
            &mut self.bufs,
            &mut self.frame,
            self.current_frame_number,
            hashing.as_mut(),
        );
        drop(hashing);
        if !framed {
            return Err(FRAMING_ERROR);
        }

        // Zero-pad the frame to a byte_boundary
        self.frame.zero_pad_to_byte_boundary();

        // CRC-16 the whole thing
        let crc = self.frame.get_write_crc16();
        if !self.frame.write_raw_uint32(u32::from(crc), 16) {
            return Err(FRAMING_ERROR);
        }

        // Write it
        self.write_frame(blocksize)?;

        // Get ready for the next frame
        self.current_sample_number = 0;
        self.current_frame_number = self.current_frame_number.wrapping_add(1);
        self.streaminfo.total_samples += u64::from(blocksize);
        Ok(())
    }

    /// `write_bitbuffer_` and `write_frame_` for an audio frame: notes the frame in the seek
    /// table if a seek point falls in it, writes it, and keeps the frame size statistics.
    fn write_frame(&mut self, samples: u32) -> Result<()> {
        let bytes = self.frame.bytes().len();

        // Mark the current seek point if hit
        if !self.seek_table.is_empty() {
            let blocksize = self.shared.s.blocksize;
            let frame_first_sample = self.samples_written;
            let frame_last_sample = frame_first_sample + u64::from(blocksize) - 1;
            let output_position = self.bytes_written;
            for i in self.first_seekpoint_to_check..self.seek_table.len() {
                let test_sample = self.seek_table[i].sample_number;
                if test_sample > frame_last_sample {
                    break;
                } else if test_sample >= frame_first_sample {
                    self.seek_table[i].sample_number = frame_first_sample;
                    self.seek_table[i].stream_offset = output_position - self.audio_offset;
                    self.seek_table[i].frame_samples = blocksize;
                    self.first_seekpoint_to_check += 1;
                    // DO NOT: "break;" and here's why:
                    // The seektable template may contain more than one target
                    // sample for any given frame; we will keep looping, generating
                    // duplicate seekpoints for them, and we'll clean it up later,
                    // just before writing the seektable back to the metadata.
                } else {
                    self.first_seekpoint_to_check += 1;
                }
            }
        }

        self.writer.write_all(self.frame.bytes())?;
        self.bytes_written += bytes as u64;
        self.samples_written += u64::from(samples);

        self.streaminfo.min_framesize = (bytes as u64).min(u64::from(self.streaminfo.min_framesize)) as u32;
        self.streaminfo.max_framesize = (bytes as u64).max(u64::from(self.streaminfo.max_framesize)) as u32;
        Ok(())
    }

    /// Encodes the samples still waiting (the last block, which may be short), completes the
    /// metadata if the output is seekable, flushes the writer and gives it back.
    ///
    /// On a seekable output the writer is left positioned at the end of the stream.
    pub fn finish(mut self) -> Result<W> {
        if self.failed {
            return Err(Error::Encode("the encoder has failed and cannot continue"));
        }

        // FLAC__stream_encoder_finish
        if self.current_sample_number != 0 {
            self.shared.s.blocksize = self.current_sample_number;
            self.resize_buffers(self.current_sample_number);
            self.process_frame()?;
        }

        if let Some(md5) = self.md5.take() {
            self.streaminfo.md5 = md5.finalize();
        }

        if let Some(update_metadata) = self.update_metadata {
            // update_metadata_: the seek table part
            let samples = self.streaminfo.total_samples;
            if !self.seek_table.is_empty() && self.seektable_offset > 0 {
                // Convert unused seekpoints to placeholders
                for p in self.seek_table.iter_mut() {
                    if p.sample_number > samples {
                        p.sample_number = SEEKPOINT_PLACEHOLDER;
                    }
                }
                metadata_write::seektable_sort(&mut self.seek_table);
            }
            let update = MetadataUpdate {
                stream_start: self.stream_start,
                streaminfo_offset: self.streaminfo_offset,
                streaminfo: &self.streaminfo,
                seektable_offset: self.seektable_offset,
                seek_table: &self.seek_table,
                stream_end: self.bytes_written,
            };
            update_metadata(&mut self.writer, &update)?;
        }

        self.writer.flush()?;
        Ok(self.writer)
    }
}

impl<W: Write + Seek> Encoder<W> {
    /// Starts a stream on an output that can be rewound (a file). [`finish`](Encoder::finish)
    /// then goes back to complete the stream info (smallest and largest frame, total samples,
    /// MD5) and the seek table.
    ///
    /// The stream starts at the writer's current position. The stream header and metadata are
    /// written before this returns.
    pub fn new_seekable(mut writer: W, config: Config) -> Result<Self> {
        let stream_start = writer.stream_position()?;
        Self::init(writer, config, Some(update_metadata::<W>), stream_start)
    }
}

/// `update_metadata_`: gets called when the encoding process has finished so that we can
/// update the STREAMINFO and SEEKTABLE blocks.
fn update_metadata<W: Write + Seek>(writer: &mut W, u: &MetadataUpdate<'_>) -> io::Result<()> {
    // All this is based on intimate knowledge of the stream header
    // layout, but a change to the header format that would break this
    // would also break all streams encoded in the previous format.
    let body = u.streaminfo.to_bytes();
    let block = u.stream_start + u.streaminfo_offset + metadata_write::BLOCK_HEADER_LENGTH as u64;

    // Write MD5 signature
    writer.seek(SeekFrom::Start(block + 18))?;
    writer.write_all(&body[18..34])?;

    // Write total samples (with the low four bits of bits per sample, which share a byte)
    writer.seek(SeekFrom::Start(block + 13))?;
    writer.write_all(&body[13..18])?;

    // Write min/max framesize
    writer.seek(SeekFrom::Start(block + 4))?;
    writer.write_all(&body[4..10])?;

    // Write seektable
    if !u.seek_table.is_empty() && u.seektable_offset > 0 {
        writer.seek(SeekFrom::Start(
            u.stream_start + u.seektable_offset + metadata_write::BLOCK_HEADER_LENGTH as u64,
        ))?;
        let mut bytes = Vec::with_capacity(u.seek_table.len() * 18);
        for p in u.seek_table {
            bytes.extend_from_slice(&metadata_write::seek_point_bytes(p));
        }
        writer.write_all(&bytes)?;
    }

    // Not in C, which closes the file: leave the output at the end of the stream.
    writer.seek(SeekFrom::Start(u.stream_start + u.stream_end))?;
    Ok(())
}

/// What `FLAC__MD5Accumulate` hashes for a block: the samples interleaved, each as its low
/// `bytes_per_sample` bytes, least significant first. They are put at the start of `out`,
/// which is made longer if it has to be, and their length is returned.
///
/// Where a sample is not a whole word, it is still written as one: its bytes and then some of
/// the sample after it, which that sample, written later, replaces. So `out` is a few bytes
/// longer than the samples, for the word that overhangs the end.
fn pack_for_md5(integer_signal: &[Vec<i32>], blocksize: usize, bytes_per_sample: usize, out: &mut Vec<u8>) -> usize {
    /// Spare bytes at the end: room for a frame of the widest kind.
    const SLACK: usize = 32;
    let channels = integer_signal.len();
    let frame = channels * bytes_per_sample;
    let len = blocksize * frame;
    if out.len() < len + SLACK {
        out.resize(len + SLACK, 0);
    }
    let block = |channel: usize| &integer_signal[channel][SIGNAL_PREFIX..SIGNAL_PREFIX + blocksize];

    /// One channel's samples, as exactly `B` bytes each, to their places in the frames (the
    /// slice starts at the channel's place in the first frame).
    #[inline(always)]
    fn exact<const B: usize>(out: &mut [u8], frame: usize, samples: &[i32]) {
        for (o, &v) in out.chunks_exact_mut(frame).zip(samples) {
            o[..B].copy_from_slice(&v.to_le_bytes()[..B]);
        }
    }
    /// The same, a sample written as `W` bytes: the bytes after the first `B` are for a later
    /// channel to replace.
    #[inline(always)]
    fn wide<const W: usize>(out: &mut [u8], frame: usize, samples: &[i32]) {
        for (o, &v) in out.chunks_exact_mut(frame).zip(samples) {
            o[..W].copy_from_slice(&v.to_le_bytes()[..W]);
        }
    }

    if channels == 2 && bytes_per_sample == 2 {
        // a frame is one word
        for ((o, &l), &r) in out.chunks_exact_mut(4).zip(block(0)).zip(block(1)) {
            o.copy_from_slice(&((l as u32 & 0xffff) | ((r as u32) << 16)).to_le_bytes());
        }
    } else {
        for channel in 0..channels {
            let place = &mut out[channel * bytes_per_sample..];
            let samples = block(channel);
            // The last channel's samples are followed by the first channel's of the next
            // frame, which are already there: no more than its own bytes. (And a frame of
            // one channel may be shorter than a word.)
            let last = channel + 1 == channels;
            match (bytes_per_sample, last) {
                (1, true) => exact::<1>(place, frame, samples),
                (1, false) => wide::<2>(place, frame, samples),
                (2, true) => exact::<2>(place, frame, samples),
                (3, true) => exact::<3>(place, frame, samples),
                // two or three bytes and a later channel in the frame, or four bytes
                _ => wide::<4>(place, frame, samples),
            }
        }
    }
    len
}

/// `FLAC__format_blocksize_is_subset`
fn format_blocksize_is_subset(blocksize: u32, sample_rate: u32) -> bool {
    if blocksize > 16384 {
        false
    } else {
        !(sample_rate <= 48000 && blocksize > 4608)
    }
}

/// `FLAC__format_sample_rate_is_subset`
fn format_sample_rate_is_subset(sample_rate: u32) -> bool {
    // sample rate is not subset if
    !(sample_rate > MAX_SAMPLE_RATE // sample rate is invalid or
        || sample_rate >= ((1u32 << 16) * 10) // sample rate is larger then or equal to 655360 or
        || (sample_rate >= (1u32 << 16) && sample_rate % 10 != 0)) // sample rate is >= 65536 and not divisible by 10
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Encodes with the kernels for this processor and with the portable ones, which must
    /// agree.
    fn encode(config: Config, samples: &[i32]) -> Vec<u8> {
        let encode = |portable_code_only: bool| {
            let config = Config { portable_code_only, ..config.clone() };
            let mut e = Encoder::new_seekable(Cursor::new(Vec::new()), config).unwrap();
            e.write_interleaved(samples).unwrap();
            e.finish().unwrap().into_inner()
        };
        let out = encode(false);
        assert!(out == encode(true), "the portable code wrote a different stream");
        out
    }

    fn stream_info(bytes: &[u8]) -> StreamInfo {
        assert_eq!(&bytes[..4], b"fLaC");
        assert_eq!(bytes[4] & 0x7f, 0);
        StreamInfo::from_bytes(bytes[8..42].try_into().unwrap())
    }

    #[test]
    fn md5_packing() {
        let blocksize = 37;
        let mut out = Vec::new();
        for bytes_per_sample in 1..=4usize {
            for channels in 1..=8usize {
                let signals: Vec<Vec<i32>> = (0..channels)
                    .map(|c| {
                        (0..SIGNAL_PREFIX + blocksize + OVERREAD)
                            .map(|i| ((i * 0x0123_4567 + c * 0x0fed_cba9) as u32 ^ 0x8765_4321) as i32)
                            .collect()
                    })
                    .collect();
                let mut want = Vec::new();
                for i in 0..blocksize {
                    for signal in &signals {
                        want.extend_from_slice(&signal[SIGNAL_PREFIX + i].to_le_bytes()[..bytes_per_sample]);
                    }
                }
                // the buffer is used again and again, for whatever was in it before
                let len = pack_for_md5(&signals, blocksize, bytes_per_sample, &mut out);
                assert_eq!(&out[..len], &want[..], "{channels} channels of {bytes_per_sample} bytes");
                out.fill(0xa5);
            }
        }
    }

    #[test]
    fn rejects_bad_settings() {
        let bad = |c: Config| Encoder::new(Vec::new(), c).is_err();
        assert!(bad(Config::new(44100, 0, 16)));
        assert!(bad(Config::new(44100, 9, 16)));
        assert!(bad(Config::new(44100, 2, 3)));
        assert!(bad(Config::new(44100, 2, 33)));
        assert!(bad(Config::new(1 << 20, 2, 16)));
        assert!(bad(Config { block_size: Some(15), ..Config::default() }));
        assert!(bad(Config { block_size: Some(65536), streamable_subset: false, ..Config::default() }));
        assert!(bad(Config { max_lpc_order: Some(33), streamable_subset: false, ..Config::default() }));
        assert!(bad(Config {
            block_size: Some(16),
            max_lpc_order: Some(32),
            streamable_subset: false,
            ..Config::default()
        }));
        assert!(bad(Config { qlp_coeff_precision: Some(4), ..Config::default() }));
        assert!(bad(Config { qlp_coeff_precision: Some(16), ..Config::default() }));
        // outside the subset unless allowed
        assert!(bad(Config::new(44100, 2, 17)));
        assert!(bad(Config { block_size: Some(8192), ..Config::default() }));
        assert!(bad(Config { max_lpc_order: Some(13), ..Config::default() }));
        assert!(bad(Config { max_residual_partition_order: Some(9), ..Config::default() }));
        assert!(bad(Config::new(700_000, 2, 16)));
        assert!(!bad(Config { streamable_subset: false, ..Config::new(44100, 2, 17) }));
        assert!(!bad(Config { block_size: Some(8192), ..Config::new(96000, 2, 24) }));
        // metadata
        assert!(bad(Config { tags: vec!["NOEQUALS".into()], ..Config::default() }));
        let icon = Picture { picture_type: 1, mime_type: "image/png".into(), width: 32, height: 32, ..Picture::default() };
        assert!(!bad(Config { pictures: vec![icon.clone()], ..Config::default() }));
        assert!(bad(Config { pictures: vec![icon.clone(), icon.clone()], ..Config::default() }));
        assert!(bad(Config { pictures: vec![Picture { width: 16, ..icon }], ..Config::default() }));
        assert!(bad(Config { padding: Some(1 << 24), ..Config::default() }));
    }

    #[test]
    fn header_of_an_empty_stream() {
        let out = encode(Config { vendor: Some("v".into()), ..Config::default() }, &[]);
        // fLaC, stream info, Vorbis comment with a one-byte vendor string and no comments
        assert_eq!(out.len(), 4 + 4 + 34 + 4 + 4 + 1 + 4);
        let si = stream_info(&out);
        assert_eq!((si.min_blocksize, si.max_blocksize), (4096, 4096));
        assert_eq!((si.sample_rate, si.channels, si.bits_per_sample), (44100, 2, 16));
        assert_eq!(si.total_samples, 0);
        // as libFLAC leaves them when no frame was written
        assert_eq!((si.min_framesize, si.max_framesize), (0xff_ffff, 0));
        // MD5 of nothing
        assert_eq!(si.md5, [0xd4, 0x1d, 0x8c, 0xd9, 0x8f, 0x00, 0xb2, 0x04, 0xe9, 0x80, 0x09, 0x98, 0xec, 0xf8, 0x42, 0x7e]);
        assert_eq!(&out[42..], &[0x84, 0, 0, 9, 1, 0, 0, 0, b'v', 0, 0, 0, 0]);
    }

    #[test]
    fn default_vendor_says_it_is_a_port() {
        let out = encode(Config::default(), &[]);
        let len = u32::from_le_bytes(out[46..50].try_into().unwrap()) as usize;
        assert_eq!(&out[50..50 + len], VENDOR_STRING.as_bytes());
        assert!(VENDOR_STRING.contains("port"));
    }

    #[test]
    fn stream_info_is_completed_on_a_seekable_output() {
        let samples: Vec<i32> = (0..2 * 10_000).map(|i| ((i * 37) % 2001) - 1000).collect();
        let out = encode(Config::default(), &samples);
        let si = stream_info(&out);
        assert_eq!(si.total_samples, 10_000);
        assert!(si.min_framesize > 0 && si.min_framesize <= si.max_framesize);
        assert!(si.max_framesize < 4096 * 4);
        assert_ne!(si.md5, [0; 16]);
        // three frames: 4096, 4096, 1808; each starts with the sync code and its number
        let audio = &out[4 + 38 + 4 + 8 + VENDOR_STRING.len()..];
        assert_eq!(&audio[..2], &[0xff, 0xf8]);
        assert_eq!(audio[4], 0);
    }

    #[test]
    fn unseekable_output_keeps_its_unknowns() {
        let samples: Vec<i32> = (0..2 * 5000).map(|i| (i % 100) - 50).collect();
        let mut config = Config::default();
        config.total_samples = Some(5000);
        config.seek_point_interval = Some(1000);
        let mut e = Encoder::new(Vec::new(), config.clone()).unwrap();
        e.write_interleaved(&samples).unwrap();
        let plain = e.finish().unwrap();
        let si = stream_info(&plain);
        assert_eq!(si.total_samples, 5000);
        assert_eq!((si.min_framesize, si.max_framesize), (0, 0));
        assert_eq!(si.md5, [0; 16]);
        // no seek table: the block after the stream info is the Vorbis comment
        assert_eq!(plain[42] & 0x7f, 4);

        // The frames are the same as on a seekable output.
        let seekable = encode(Config { seek_point_interval: None, ..config }, &samples);
        assert_eq!(plain.len(), seekable.len());
        assert_eq!(&plain[42..], &seekable[42..]);
    }

    #[test]
    fn seek_table_is_filled_in() {
        let samples: Vec<i32> = (0..20_000).map(|i| (i % 300) - 150).collect();
        let mut config = Config::new(8000, 1, 16);
        config.total_samples = Some(20_000);
        config.seek_point_interval = Some(5000);
        config.vendor = Some(String::new());
        let out = encode(config, &samples);
        assert_eq!(out[42], 3);
        assert_eq!(&out[43..46], &[0, 0, 72]);
        let point = |i: usize| {
            let p = &out[46 + 18 * i..46 + 18 * (i + 1)];
            (
                u64::from_be_bytes(p[..8].try_into().unwrap()),
                u64::from_be_bytes(p[8..16].try_into().unwrap()),
                u16::from_be_bytes(p[16..].try_into().unwrap()),
            )
        };
        // targets 0, 5000, 10000, 15000 fall in the frames starting at 0, 4096, 8192, 12288
        assert_eq!(point(0), (0, 0, 4096));
        assert_eq!(point(1).0, 4096);
        assert_eq!(point(2).0, 8192);
        assert_eq!(point(3).0, 12288);
        // the offsets point at frame headers
        let audio = 46 + 72 + 4 + 8;
        for i in 0..4 {
            let at = audio + point(i).1 as usize;
            assert_eq!(&out[at..at + 2], &[0xff, 0xf8], "point {i}");
        }
    }

    #[test]
    fn seek_table_with_a_wrong_length_up_front() {
        let seek_points = |out: &[u8]| -> Vec<u64> {
            assert_eq!(out[42] & 0x7f, 3);
            let len = u32::from_be_bytes([0, out[43], out[44], out[45]]) as usize;
            out[46..46 + len].chunks_exact(18).map(|p| u64::from_be_bytes(p[..8].try_into().unwrap())).collect()
        };
        let samples: Vec<i32> = (0..10_000).map(|i| (i % 200) - 100).collect();
        let mut config = Config::new(8000, 1, 16);
        config.seek_point_interval = Some(3000);
        const PLACEHOLDER: u64 = u64::MAX;
        // More samples promised than written. The targets are 0, 3000, ... 18000; the frames
        // start at 0, 4096 and 8192. 0 and 3000 fall in the same frame, and one of the two
        // becomes a placeholder; so do the three targets that were never reached. Placeholders
        // sort to the end.
        config.total_samples = Some(20_000);
        let out = encode(config.clone(), &samples);
        assert_eq!(seek_points(&out), [0, 4096, 8192, PLACEHOLDER, PLACEHOLDER, PLACEHOLDER, PLACEHOLDER]);
        assert_eq!(stream_info(&out).total_samples, 10_000);
        // fewer promised than written: the table covers only the promised part
        config.total_samples = Some(5000);
        let out = encode(config.clone(), &samples);
        assert_eq!(seek_points(&out), [0, PLACEHOLDER]);
        // points closer together than the blocks
        config.total_samples = Some(10_000);
        config.seek_point_interval = Some(2500);
        let out = encode(config, &samples);
        assert_eq!(seek_points(&out), [0, 4096, PLACEHOLDER, PLACEHOLDER]);
    }

    #[test]
    fn starts_where_the_writer_is() {
        let mut cursor = Cursor::new(b"JUNKJUNK".to_vec());
        cursor.set_position(8);
        let samples: Vec<i32> = (0..2 * 3000).map(|i| (i % 64) - 32).collect();
        let mut e = Encoder::new_seekable(cursor, Config::default()).unwrap();
        e.write_interleaved(&samples).unwrap();
        let mut cursor = e.finish().unwrap();
        let end = cursor.stream_position().unwrap();
        let out = cursor.into_inner();
        assert_eq!(end as usize, out.len());
        assert_eq!(&out[..8], b"JUNKJUNK");
        assert_eq!(out[8..], encode(Config::default(), &samples)[..]);
    }

    #[test]
    fn sample_range_is_checked() {
        let mut e = Encoder::new(Vec::new(), Config::new(44100, 1, 16)).unwrap();
        assert!(e.write_interleaved(&[32767, -32768]).is_ok());
        assert!(e.write_interleaved(&[32768]).is_err());
        // and the encoder stays failed
        assert!(e.write_interleaved(&[0]).is_err());
        assert!(e.finish().is_err());

        let mut e = Encoder::new(Vec::new(), Config::new(44100, 2, 16)).unwrap();
        assert!(e.write_interleaved(&[1, 2, 3]).is_err());
        assert!(e.write_interleaved(&[1, 2]).is_ok());
    }

    #[test]
    fn left_justified_input_is_the_same_audio() {
        for bps in [8u32, 16, 20, 24, 32] {
            let right: Vec<i32> =
                (0..2 * 5000i64).map(|i| (((i * 7919) % (1i64 << bps)) - (1i64 << (bps - 1))) as i32).collect();
            let left: Vec<i32> = right.iter().map(|&v| ((v as u32) << (32 - bps)) as i32).collect();
            let a = encode(Config::new(48000, 2, bps), &right);
            let mut e = Encoder::new_seekable(Cursor::new(Vec::new()), Config::new(48000, 2, bps)).unwrap();
            e.write_interleaved_left_justified(&left).unwrap();
            let b = e.finish().unwrap().into_inner();
            assert_eq!(a, b, "{bps} bits");
        }
    }

    #[test]
    fn chunking_of_the_input_does_not_matter() {
        let samples: Vec<i32> = (0..3 * 9000).map(|i| ((i * i) % 4001) - 2000).collect();
        let whole = encode(Config::new(32000, 3, 16), &samples);
        for chunk in [3usize, 300, 4096 * 3, 4097 * 3, 5000 * 3] {
            let mut e = Encoder::new_seekable(Cursor::new(Vec::new()), Config::new(32000, 3, 16)).unwrap();
            for c in samples.chunks(chunk) {
                e.write_interleaved(c).unwrap();
            }
            e.write_interleaved(&[]).unwrap();
            assert_eq!(e.finish().unwrap().into_inner(), whole, "chunks of {chunk}");
        }
    }

    #[test]
    fn levels_and_overrides_produce_streams() {
        let samples: Vec<i32> = (0..2 * 9000)
            .map(|i| {
                let t = (i / 2) as f64;
                ((t * 0.05).sin() * 8000.0 + (t * 0.31).sin() * 900.0) as i32 + (i % 7)
            })
            .collect();
        let mut sizes = Vec::new();
        for level in 0..=8 {
            let out = encode(Config { level, ..Config::default() }, &samples);
            assert_eq!(stream_info(&out).total_samples, 9000);
            sizes.push(out.len());
        }
        // higher levels should not be much worse than level 0 on a tonal signal
        assert!(sizes[8] < sizes[0], "{sizes:?}");
        // level 9 and up mean 8
        assert_eq!(encode(Config { level: 99, ..Config::default() }, &samples).len(), sizes[8]);
        let overrides = Config {
            level: 8,
            block_size: Some(1000),
            max_lpc_order: Some(12),
            qlp_coeff_precision_search: Some(true),
            exhaustive_model_search: Some(true),
            apodization: Some("tukey(0.5);partial_tukey(2);punchout_tukey(3)".into()),
            min_residual_partition_order: Some(1),
            max_residual_partition_order: Some(8),
            mid_side: Some(true),
            loose_mid_side: Some(false),
            ..Config::default()
        };
        let out = encode(overrides, &samples);
        let si = stream_info(&out);
        assert_eq!((si.min_blocksize, si.total_samples), (1000, 9000));
    }

    /// Whatever kernels the processor gets, and however the channels are grouped for them, the
    /// files are those of the portable code.
    #[test]
    fn the_processors_kernels_write_the_portable_files() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for channels in [1u32, 2, 3, 6, 8] {
            for bits in [8u32, 16, 24, 32] {
                let top = f64::from(i32::MAX >> (32 - bits));
                let samples: Vec<i32> = (0..channels as usize * 9001)
                    .map(|i| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        let (t, channel) = ((i / channels as usize) as f64, (i % channels as usize) as f64);
                        let noise = (seed >> 40) as f64 / (1u64 << 24) as f64 - 0.5;
                        // the last block of the second channel is silent
                        let loud = if channel == 1.0 && t > 8192.0 { 0.0 } else { 0.6 };
                        (top * loud * ((t * (0.02 + 0.01 * channel)).sin() + 0.05 * noise)) as i32
                    })
                    .collect();
                for level in 0..=8 {
                    for limit_min_bitrate in [false, true] {
                        let config = Config { level, limit_min_bitrate, streamable_subset: false, ..Config::new(48000, channels, bits) };
                        let portable = encode(Config { portable_code_only: true, ..config.clone() }, &samples);
                        assert!(encode(config, &samples) == portable, "{channels} channels of {bits} bits at level {level}");
                    }
                }
            }
        }
    }
}
