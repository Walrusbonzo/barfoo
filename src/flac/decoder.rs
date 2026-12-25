// Ported from libFLAC (src/libFLAC/stream_decoder.c).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Decoding native FLAC streams.
//!
//! ```no_run
//! use crate::flac::decoder::{Decoder, Justify};
//!
//! let file = std::fs::File::open("music.flac")?;
//! let mut decoder = Decoder::new(file)?;
//! let info = decoder.stream_info().clone();
//! let mut samples = Vec::new();
//! while let Some(block) = decoder.read_interleaved(&mut samples, Justify::Left)? {
//!     // `samples` now ends with `block.samples * block.channels` new values.
//!     # let _ = (block, &info);
//!     samples.clear();
//! }
//! # Ok::<(), crate::flac::Error>(())
//! ```
//!
//! # How this follows libFLAC
//!
//! The decoder gives the same samples as libFLAC for every stream libFLAC decodes, and treats
//! damage the same way: a frame with a bad header, a bad CRC or impossible contents is dropped,
//! decoding resumes at the next frame that checks out, and when whole frames have gone missing
//! between two good ones the gap is filled with silence (up to 5 seconds or 50 blocks, as in
//! libFLAC). Each such event is recorded for [`Decoder::take_errors`].
//!
//! It differs in how it gets there. A frame is decoded from memory in two passes (see the
//! module `frame`): the first reads its bits, the second undoes the predictions, in place, in
//! the buffer the samples are handed out from. Its CRC-16 is computed over its bytes in one go.
//!
//! # Processor-specific code
//!
//! On x86-64 the hot loops exist twice, and the copy to use is chosen at run time, as libFLAC
//! chooses its Rice reader:
//!
//! - One copy is for any x86-64 processor. It is safe Rust, but for one unaligned load in the bit reader.
//! - The other is for processors with AVX2, BMI1, BMI2, LZCNT and MOVBE. Its bit reading is the
//!   same source compiled for those instructions. Its second pass is hand-written AVX2
//!   (the module `x86`), which undoes the predictions of two or four channels at once: each
//!   channel's prediction is a chain in which every sample waits for the one before, so one
//!   channel cannot go faster, but several chains can share the same instructions. A stereo
//!   frame has only two channels, so the decoder reads the bits of the next frame as well
//!   when it is already buffered, and does the second pass over both frames together; the
//!   second frame's samples wait in a buffer of their own until their turn comes (see
//!   `judge_frame`). CRC-16 is computed by carry-less multiplication where the processor has
//!   it (the module `crc`). Where the processor also has AVX-512, the 64-bit predictors of
//!   high order (24-bit audio at the higher compression levels) use it, as four channels of
//!   those need more registers than AVX2 has.
//!
//! Both copies give the same samples and the same error reports for any input, and
//! [`Options::portable_code_only`] forces the first, which is how the tests prove it. The
//! `unsafe` code is confined to calling the second copy after the processor has been asked
//! (in the modules `frame` and `crc`), to calling the AVX-512 loop likewise, to the bit reader's
//! load, to the loads and stores of the vector code, and to MD5's assembly. Other architectures use the first copy's source, and 64-bit ARM
//! with it NEON's version of the second pass, for two channels at once (the module `arm`), and
//! of CRC-16 (`crc/arm`).
//!
//! Deliberate differences from libFLAC:
//!
//! - A stream must start with the `fLaC` marker (after any ID3v2 tag). libFLAC also accepts a
//!   stream that starts at a frame, or with unrelated bytes before the first frame; here that
//!   needs [`Options::allow_missing_header`], and without it such input is [`Error::NotFlac`].
//! - A frame may not take more than 256 bits per sample (plus a fixed allowance); one that
//!   does is treated as damage. libFLAC has no such limit. No encoder comes near it (it takes
//!   Rice parameters chosen absurdly small), and it bounds what damaged input can make the
//!   decoder buffer: at most twice the largest such frame, about 34 MiB for the largest header
//!   the format allows, and 0.5 MiB for stereo blocks of 4096.
//! - Seeking in a stream whose stream info gives no total: libFLAC then guesses the upper bound
//!   of its search and can fail to find samples near the end. Here the guess is replaced as
//!   soon as the search learns better, so those seeks succeed.
//! - A malformed metadata block ends metadata reading and decoding goes on from the block's
//!   contents, as in libFLAC, but the blocks before it stay available.
//! - A stream without a stream info block is decoded as libFLAC decodes it; since there is then
//!   no stream info to show, one is made up from the first frame.
//! - Smaller things: any number of ID3v2 tags, and an ID3v2.4 footer, are skipped before the
//!   marker (libFLAC skips one tag); a picture's type is kept as stored (libFLAC turns types it
//!   does not know into 0); a stream may hold at most 65536 metadata blocks; and after a seek
//!   that fails the decoder is back where it was, with no need for a flush.

mod frame;
mod input;
mod output;
mod restore;
#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
mod arm;
#[cfg(target_arch = "x86_64")]
mod x86;

use std::io::{Read, Seek};

use super::crc::{crc16, crc16_portable};
use super::error::{Error, Result};
use super::format::{
    MetadataBlock, SeekPoint, StreamInfo, VorbisComment, BLOCK_PADDING, SEEKPOINT_PLACEHOLDER, STREAM_MARKER,
};
use super::md5::Md5;
use super::metadata_read;
use frame::{Assignment, Fault, FrameHeader, HeaderContext, HeaderOutcome, ReadFrame, MAX_HEADER_LENGTH};
use input::Input;

/// How to decode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Compute the MD5 of the decoded audio and compare it with the one in the stream info at
    /// the end ([`Decoder::md5_matches`]). Off by default: it costs a large share of the
    /// decoding time. Seeking turns it off, as the audio is then not decoded in full.
    pub verify_md5: bool,
    /// Accept a stream that has no `fLaC` marker and no metadata but starts at a frame, possibly
    /// after bytes that are not FLAC (a stream joined midway). The stream info is then made up
    /// from the first frame that decodes. Off by default.
    pub allow_missing_header: bool,
    /// Use only the code compiled for the processor family's baseline instruction set, not the
    /// copy for newer processors that is otherwise chosen at run time. The samples are the
    /// same either way; this is for testing that, and for timing.
    pub portable_code_only: bool,
}

/// Where a sample sits in the `i32` it is delivered in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Justify {
    /// The sample's value as it is: a 16-bit sample is between -32768 and 32767.
    Right,
    /// Shifted up to fill the `i32`: full scale is the same at every sample size.
    Left,
}

/// What a block of decoded audio is: one frame of the stream, or what is left of one after a
/// seek into its middle, or a block of silence standing in for lost frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockInfo {
    /// Number of the block's first sample, counted per channel from the start of the stream.
    pub first_sample: u64,
    /// Samples per channel in the block.
    pub samples: u32,
    /// Channels in the block. A stream may change this between frames, though few do.
    pub channels: u32,
    /// Bits per sample of the block.
    pub bits_per_sample: u32,
    /// Sample rate of the block in Hz.
    pub sample_rate: u32,
}

/// A block of decoded audio, one slice per channel, borrowed from the decoder's buffers.
#[derive(Clone, Copy, Debug)]
pub struct Block<'a> {
    info: BlockInfo,
    /// The channels one after another, `stride` apart, or one channel's worth of zeros shared
    /// by every channel of a silent block (`stride` 0).
    planes: &'a [i32],
    stride: usize,
    /// Samples at the start of each channel that are not part of the block.
    skip: usize,
}

impl<'a> Block<'a> {
    pub fn info(&self) -> BlockInfo {
        self.info
    }

    /// Number of the block's first sample.
    pub fn first_sample(&self) -> u64 {
        self.info.first_sample
    }

    /// Samples per channel.
    pub fn samples(&self) -> usize {
        self.info.samples as usize
    }

    pub fn channels(&self) -> usize {
        self.info.channels as usize
    }

    pub fn bits_per_sample(&self) -> u32 {
        self.info.bits_per_sample
    }

    pub fn sample_rate(&self) -> u32 {
        self.info.sample_rate
    }

    /// The samples of one channel, right-justified. Empty if there is no such channel.
    pub fn channel(&self, index: usize) -> &'a [i32] {
        if index >= self.channels() {
            return &[];
        }
        let start = index * self.stride + self.skip;
        self.planes.get(start..start + self.samples()).unwrap_or(&[])
    }

    /// Appends the block to `out` as interleaved samples.
    pub fn interleave_into(&self, out: &mut Vec<i32>, justify: Justify) {
        let mut planes: [&[i32]; 8] = [&[]; 8];
        let channels = self.channels().min(8);
        for (index, plane) in planes.iter_mut().enumerate().take(channels) {
            *plane = self.channel(index);
        }
        output::interleave(out, &planes[..channels], shift_for(justify, self.info.bits_per_sample));
    }
}

/// What kind of damage the decoder met. The names follow libFLAC's
/// `FLAC__StreamDecoderErrorStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameErrorKind {
    /// Bytes that are not part of a frame were skipped, or a frame's contents were impossible.
    LostSync,
    /// A frame header was corrupt (its CRC-8 did not match, or it held a forbidden value).
    BadHeader,
    /// A frame's CRC-16 did not match its contents.
    CrcMismatch,
    /// A frame used a reserved code: it may come from a later version of the format.
    Unparseable,
    /// A frame decoded to samples too large for its sample size.
    OutOfBounds,
    /// One or more whole frames were missing; silence was put in their place where possible.
    MissingFrame,
    /// A metadata block was malformed.
    BadMetadata,
}

/// A piece of damage the decoder found and went past.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameError {
    pub kind: FrameErrorKind,
    /// Offset in the stream, in bytes, of the frame or the stray bytes concerned.
    pub byte_offset: u64,
    /// The decoder's position in samples when it found the damage: the end of the last good
    /// frame before it.
    pub sample: u64,
}

/// No more than this many errors are kept between calls of [`Decoder::take_errors`].
const MAX_KEPT_ERRORS: usize = 1024;

/// A stream may not have more metadata blocks than this. libFLAC has no limit; this one keeps
/// a stream of empty blocks from taking twenty times its own size in memory.
const MAX_METADATA_BLOCKS: usize = 65536;

/// libFLAC gives up on a seek after this many unparseable frames in a row.
const MAX_UNPARSEABLE_WHILE_SEEKING: u32 = 20;

/// A seek that has not found its frame after this many probes has failed. libFLAC has no such
/// limit and relies on its bounds closing in; a damaged stream should not be able to keep it
/// (or this) going.
const MAX_SEEK_PROBES: u32 = 4096;

/// How many bytes to have buffered before starting on a frame when nothing better is known.
const DEFAULT_FRAME_BYTES: usize = 16 * 1024;

/// The most bytes a frame with this header may take: 256 bits for every sample, room for the
/// subframe headers (32 warm-up samples and 32 coefficients at most), and the frame's own header
/// and CRC. The reference encoder's worst case, with verbatim subframes turned off, is a few
/// bits more than the sample size.
fn frame_byte_limit(header: &FrameHeader) -> usize {
    64 + header.channels as usize * (512 + header.blocksize as usize * BYTES_PER_SAMPLE_LIMIT)
}

const BYTES_PER_SAMPLE_LIMIT: usize = 32;

/// The largest value of [`frame_byte_limit`].
const MAX_FRAME_BYTES: usize = 64 + 8 * (512 + 65535 * BYTES_PER_SAMPLE_LIMIT);

fn shift_for(justify: Justify, bits_per_sample: u32) -> u32 {
    match justify {
        Justify::Right => 0,
        Justify::Left => 32u32.saturating_sub(bits_per_sample),
    }
}

/// A frame that has been parsed into the sample buffers but not yet finished.
struct RawFrame {
    header: FrameHeader,
    wide_side: bool,
    /// Stream offset of the frame's first byte.
    offset: u64,
}

/// A finished frame waiting in the sample buffers to be handed out.
#[derive(Clone, Copy)]
struct Pending {
    header: FrameHeader,
    /// Leading samples to leave out (after a seek into the frame).
    skip: u32,
}

/// Silence to hand out before the pending frame, in place of frames that were lost.
#[derive(Clone, Copy)]
struct SilenceRun {
    next_sample: u64,
    blocksize: u32,
    remaining: u32,
    channels: u32,
    bits_per_sample: u32,
    sample_rate: u32,
}

/// What `step` produced.
enum Delivered {
    /// The block is in the sample buffers.
    Frame { info: BlockInfo, skip: usize, stride: usize },
    /// The block is silence.
    Silence(BlockInfo),
    /// The block has already been appended to the caller's vector.
    Appended(BlockInfo),
}

/// A frame decoded ahead of its turn, together with the frame before it (see
/// [`judge_frame`]). Its samples wait in the decoder's second sample buffer. It stands for
/// what judging the bytes at `offset` under `context` gives, and is used only if that is
/// exactly what comes to be asked.
#[derive(Clone, Copy)]
struct Ahead {
    /// Stream offset of the frame's first byte.
    offset: u64,
    /// What the header parser was told about the stream.
    context: HeaderContext,
    header: FrameHeader,
    /// Length of the frame in bytes, CRC-16 included.
    length: usize,
}

/// What became of the bytes at a sync code.
enum Verdict {
    Frame { header: FrameHeader, wide_side: bool, length: usize },
    /// Not a frame: report `kind` if any, and go on searching `resume` bytes further.
    Reject { kind: Option<FrameErrorKind>, resume: usize, header_was_good: bool },
    /// More bytes must be buffered before this frame can be judged.
    NeedMore(usize),
    /// The stream ends inside the frame header.
    EndOfStream,
}

/// A FLAC decoder reading from `R`.
pub struct Decoder<R> {
    input: Input<R>,
    options: Options,

    stream_info: StreamInfo,
    /// False when the stream had no stream info block and `stream_info` was made up from the
    /// first frame.
    has_stream_info: bool,
    metadata: Vec<MetadataBlock>,
    /// Index in `metadata` of the seek table in use.
    seek_table: Option<usize>,
    /// Index in `metadata` of the first tag block.
    tags: Option<usize>,
    /// Stream offset of the first frame (0 if the metadata did not end properly).
    first_frame_offset: u64,
    /// Stream offset where the search for audio began.
    audio_start: u64,

    // The state libFLAC keeps between frames.
    fixed_block_size: u32,
    samples_decoded: u64,
    last_frame: Option<FrameHeader>,
    last_channels: u32,
    last_bits_per_sample: u32,
    error_has_been_sent: bool,
    is_seeking: bool,
    unparseable_frame_count: u32,
    seek_aborted: bool,
    finished: bool,
    frames_decoded: u64,

    /// The channels of the current frame one after another, a block size apart.
    samples: Vec<i32>,
    /// The same for a frame decoded ahead of its turn; swapped with `samples` when its turn
    /// comes.
    ahead_samples: Vec<i32>,
    ahead: Option<Ahead>,
    /// A side channel of 33-bit samples.
    wide: Vec<i64>,
    /// Zeros for silent blocks.
    silence_samples: Vec<i32>,
    /// Scratch space for the bytes that go into the MD5.
    packed: Vec<u8>,
    pending: Option<Pending>,
    /// Stream offset of the frame in `pending`.
    pending_offset: u64,
    silence: Option<SilenceRun>,
    /// Drop decoded samples before this one (set when a failed seek is undone).
    trim_to: Option<u64>,
    /// Bytes to have buffered before starting on a frame.
    want: usize,

    errors: Vec<FrameError>,
    md5: Option<Md5>,
    md5_matches: Option<bool>,
    stream_length: Option<u64>,
}

impl<R: Read> Decoder<R> {
    /// Opens a stream: skips any ID3v2 tags in front, checks the `fLaC` marker and reads all the
    /// metadata. The first call to [`Self::next_block`] or [`Self::read_interleaved`] gives the
    /// first block of audio.
    pub fn new(reader: R) -> Result<Self> {
        Self::with_options(reader, Options::default())
    }

    /// [`Self::new`] with options.
    pub fn with_options(reader: R, options: Options) -> Result<Self> {
        let mut decoder = Decoder {
            input: Input::new(reader),
            options,
            stream_info: StreamInfo::default(),
            has_stream_info: false,
            metadata: Vec::new(),
            seek_table: None,
            tags: None,
            first_frame_offset: 0,
            audio_start: 0,
            fixed_block_size: 0,
            samples_decoded: 0,
            last_frame: None,
            last_channels: 0,
            last_bits_per_sample: 0,
            error_has_been_sent: false,
            is_seeking: false,
            unparseable_frame_count: 0,
            seek_aborted: false,
            finished: false,
            frames_decoded: 0,
            samples: Vec::new(),
            ahead_samples: Vec::new(),
            ahead: None,
            wide: Vec::new(),
            silence_samples: Vec::new(),
            packed: Vec::new(),
            pending: None,
            pending_offset: 0,
            silence: None,
            trim_to: None,
            want: DEFAULT_FRAME_BYTES,
            errors: Vec::new(),
            md5: None,
            md5_matches: None,
            stream_length: None,
        };
        decoder.open()?;
        Ok(decoder)
    }

    /// The stream info block. If the stream has none (see [`Options::allow_missing_header`]),
    /// the sample rate, channels and sample size of the first frame, and zero for the rest.
    pub fn stream_info(&self) -> &StreamInfo {
        &self.stream_info
    }

    /// Every metadata block, in stream order. Padding is listed by its length only.
    pub fn metadata(&self) -> &[MetadataBlock] {
        &self.metadata
    }

    /// The stream's tags: its first Vorbis comment block.
    pub fn tags(&self) -> Option<&VorbisComment> {
        match self.tags.and_then(|i| self.metadata.get(i)) {
            Some(MetadataBlock::VorbisComment(tags)) => Some(tags),
            _ => None,
        }
    }

    /// The speaker layout, if the tags give one in `WAVEFORMATEXTENSIBLE_CHANNEL_MASK`: bit n
    /// set means the speaker with number n of the WAVE format's list is present, and the
    /// channels are those speakers in ascending order.
    pub fn channel_mask(&self) -> Option<u32> {
        self.tags().and_then(metadata_read::channel_mask)
    }

    /// The stream's seek table, if it has one.
    pub fn seek_table(&self) -> Option<&[SeekPoint]> {
        match self.seek_table.and_then(|i| self.metadata.get(i)) {
            Some(MetadataBlock::SeekTable(points)) => Some(points),
            _ => None,
        }
    }

    /// Decodes the next block. The samples are borrowed from the decoder, one slice per
    /// channel, right-justified. `None` at the end of the stream.
    ///
    /// An `Err` is an I/O error, or [`Error::Decode`] when the stream ended and not one frame
    /// of it could be decoded. Damage that could be skipped is not an error: see
    /// [`Self::take_errors`].
    pub fn next_block(&mut self) -> Result<Option<Block<'_>>> {
        Ok(match self.step(None)? {
            None => None,
            Some(Delivered::Frame { info, skip, stride }) => Some(Block { info, planes: &self.samples, stride, skip }),
            Some(Delivered::Silence(info)) => Some(Block { info, planes: &self.silence_samples, stride: 0, skip: 0 }),
            // `step` appends only when it is given a vector.
            Some(Delivered::Appended(info)) => Some(Block { info, planes: &[], stride: 0, skip: 0 }),
        })
    }

    /// Decodes the next block and appends it to `out` as interleaved samples:
    /// `samples * channels` values, the channels of each sample in order. Returns the block's
    /// description, or `None` at the end of the stream (errors as for [`Self::next_block`]).
    ///
    /// This is the fastest way to get interleaved audio: for stereo the decorrelation, the
    /// interleaving and the justification are done in one pass.
    pub fn read_interleaved(&mut self, out: &mut Vec<i32>, justify: Justify) -> Result<Option<BlockInfo>> {
        Ok(match self.step(Some((out, justify)))? {
            None => None,
            Some(Delivered::Appended(info) | Delivered::Silence(info) | Delivered::Frame { info, .. }) => Some(info),
        })
    }

    /// Sample number of the next block: where decoding stands in the stream.
    pub fn position(&self) -> u64 {
        if let Some(target) = self.trim_to {
            return target;
        }
        if let Some(run) = self.silence.filter(|run| run.remaining > 0) {
            return run.next_sample;
        }
        match self.pending {
            Some(pending) => pending.header.sample_number.wrapping_add(u64::from(pending.skip)),
            None => self.samples_decoded,
        }
    }

    /// The damage found and skipped since the last call (or since the stream was opened), in
    /// the order it was met. At most 1024 are kept between calls.
    pub fn take_errors(&mut self) -> Vec<FrameError> {
        std::mem::take(&mut self.errors)
    }

    /// Whether the MD5 of the decoded audio matched the stream's. `None` until the end of the
    /// stream has been reached, and also if [`Options::verify_md5`] is off, the stream carries
    /// no MD5 (all zeros), or a seek was made.
    pub fn md5_matches(&self) -> Option<bool> {
        self.md5_matches
    }

    /// Gives the reader back.
    pub fn into_inner(self) -> R {
        self.input.into_inner()
    }

    // ---------------------------------------------------------------------------------------
    // Opening: find_metadata_, skip_id3v2_tag_ and read_metadata_.
    // ---------------------------------------------------------------------------------------

    fn open(&mut self) -> Result<()> {
        // An ID3v2 tag: "ID3", version (2 bytes), flags, then the length as four 7-bit bytes.
        // An ID3v2.4 footer, if there is one, repeats the header after the tag.
        loop {
            self.input.fill(10)?;
            let data = self.input.data();
            if data.len() >= 10 && (data.starts_with(b"ID3") || data.starts_with(b"3DI")) {
                let is_footer = data[0] == b'3';
                let length = data[6..10].iter().fold(0u64, |n, &b| n << 7 | u64::from(b & 0x7f));
                self.input.consume(10);
                if !is_footer && !self.input.skip(length)? {
                    return Err(Error::NotFlac);
                }
            } else {
                break;
            }
        }

        self.input.fill(4)?;
        if !self.input.data().starts_with(&STREAM_MARKER) {
            if !self.options.allow_missing_header {
                return Err(Error::NotFlac);
            }
            // A bare stream of frames. Everything from here on is searched for frames.
            self.audio_start = self.input.position();
            return if self.prime_from_first_frame()? { Ok(()) } else { Err(Error::NotFlac) };
        }
        self.input.consume(4);
        self.read_metadata()?;

        self.audio_start = self.input.position();
        // The stream info may say how large frames get; believe it up to a point.
        if self.has_stream_info && self.stream_info.max_framesize > 0 {
            self.want = self.want.max((self.stream_info.max_framesize as usize + 16).min(256 * 1024));
        }
        if !self.has_stream_info && !self.prime_from_first_frame()? {
            return Err(Error::Metadata("no stream info block, and no frame to take its place"));
        }
        if self.options.verify_md5 && self.has_stream_info && self.stream_info.md5 != [0; 16] {
            self.md5 = Some(Md5::new());
        }
        Ok(())
    }

    fn read_metadata(&mut self) -> Result<()> {
        const TRUNCATED: Error = Error::Metadata("the stream ends inside the metadata");
        loop {
            let block_offset = self.input.position();
            self.input.fill(4)?;
            let data = self.input.data();
            if data.len() < 4 {
                return Err(TRUNCATED);
            }
            if self.metadata.len() >= MAX_METADATA_BLOCKS {
                return Err(Error::Metadata("too many metadata blocks"));
            }
            let is_last = data[0] & 0x80 != 0;
            let block_type = data[0] & 0x7f;
            let length = u32::from(data[1]) << 16 | u32::from(data[2]) << 8 | u32::from(data[3]);
            self.input.consume(4);

            if block_type == BLOCK_PADDING {
                if !self.input.skip(u64::from(length))? {
                    return Err(TRUNCATED);
                }
                self.metadata.push(MetadataBlock::Padding(length));
            } else {
                let body = self.input.read_vec(length as usize)?;
                if body.len() < length as usize {
                    return Err(TRUNCATED);
                }
                let Some(block) = metadata_read::parse_block(block_type, &body) else {
                    // libFLAC: "We cannot know whether the length or the content was corrupt, so
                    // stop parsing metadata". It goes on to look for frames from where it stood
                    // in the block, so the block's contents are searched too.
                    self.report(FrameErrorKind::BadMetadata, block_offset);
                    self.input.unread(&body);
                    return Ok(());
                };
                let index = self.metadata.len();
                match &block {
                    // A later block of the same kind replaces an earlier one, as in libFLAC.
                    MetadataBlock::StreamInfo(info) => {
                        self.stream_info = info.clone();
                        self.has_stream_info = true;
                    }
                    // An empty seek table means no seek table.
                    MetadataBlock::SeekTable(points) => self.seek_table = (!points.is_empty()).then_some(index),
                    MetadataBlock::VorbisComment(_) => self.tags = self.tags.or(Some(index)),
                    _ => {}
                }
                self.metadata.push(block);
            }
            if is_last {
                self.first_frame_offset = self.input.position();
                return Ok(());
            }
        }
    }

    /// For a stream without stream info: decodes the first frame, keeps it for the first call
    /// that asks for audio, and makes up a stream info from it. False if there is no frame.
    fn prime_from_first_frame(&mut self) -> Result<bool> {
        loop {
            let Some(raw) = self.read_frame()? else { return Ok(false) };
            if self.finish_into_pending(raw) {
                break;
            }
        }
        if let Some(pending) = self.pending {
            self.stream_info = StreamInfo {
                sample_rate: pending.header.sample_rate,
                channels: pending.header.channels,
                bits_per_sample: pending.header.bits_per_sample,
                ..StreamInfo::default()
            };
        }
        Ok(true)
    }

    // ---------------------------------------------------------------------------------------
    // Decoding: frame_sync_, read_frame_ and write_audio_frame_to_client_.
    // ---------------------------------------------------------------------------------------

    /// Records a piece of damage (libFLAC's `send_error_to_client_`).
    fn report(&mut self, kind: FrameErrorKind, byte_offset: u64) {
        if self.is_seeking {
            // Landing in the middle of a frame is expected while seeking. Only runs of
            // unparseable frames are counted, to give up on a stream from the future.
            if kind == FrameErrorKind::Unparseable {
                self.unparseable_frame_count += 1;
            }
            return;
        }
        self.error_has_been_sent = true;
        if self.errors.len() < MAX_KEPT_ERRORS {
            self.errors.push(FrameError { kind, byte_offset, sample: self.samples_decoded });
        }
    }

    fn header_context(&self) -> HeaderContext {
        HeaderContext {
            has_stream_info: self.has_stream_info,
            min_blocksize: self.stream_info.min_blocksize,
            max_blocksize: self.stream_info.max_blocksize,
            sample_rate: self.stream_info.sample_rate,
            bits_per_sample: self.stream_info.bits_per_sample,
            fixed_block_size: self.fixed_block_size,
        }
    }

    /// Finds the next frame that parses and whose CRC-16 matches, and leaves its channels in
    /// the sample buffers, not yet decorrelated. `None` at the end of the stream (or, while
    /// seeking, when the search is abandoned).
    fn read_frame(&mut self) -> Result<Option<RawFrame>> {
        // libFLAC reports lost sync once per search for a sync code.
        let mut first = true;
        // Bytes this frame turned out to need beyond the usual.
        let mut need = 0usize;
        loop {
            if self.is_seeking && self.unparseable_frame_count > MAX_UNPARSEABLE_WHILE_SEEKING {
                self.seek_aborted = true;
                return Ok(None);
            }
            // With frames taken two at a time, two should be buffered.
            let look_ahead = !self.is_seeking && frame::two_frames_at_once_pays(self.options.portable_code_only);
            let want = if look_ahead { self.want.saturating_mul(2) } else { self.want };
            self.input.fill(want.max(need))?;
            let start = self.input.position();
            let at_eof = self.input.at_eof();

            // Look for the sync code: 0xff, then 0xf8 or 0xf9.
            let data = self.input.data();
            let Some(at) = find_sync(data) else {
                // A last 0xff may be the first half of a sync code that is not buffered yet.
                let keep = usize::from(!at_eof && data.last() == Some(&0xff));
                let junk = data.len() - keep;
                // At the very end a lone 0xff is read as the start of a sync code that never
                // completes, which libFLAC does not report.
                let reportable = junk - usize::from(at_eof && data.last() == Some(&0xff));
                self.input.consume(junk);
                if reportable > 0 && first {
                    self.report(FrameErrorKind::LostSync, start);
                    first = false;
                }
                if at_eof {
                    return Ok(None);
                }
                continue;
            };
            if at > 0 {
                if first {
                    self.report(FrameErrorKind::LostSync, start);
                    first = false;
                }
                self.input.consume(at);
                continue;
            }

            let context = self.header_context();
            let portable = self.options.portable_code_only;
            // Was this frame decoded along with the one before it? What was found then holds
            // if the same bytes are being judged in the same light.
            let known = self.ahead.take().filter(|ahead| {
                ahead.offset == start && ahead.context == context && ahead.length <= self.input.available()
            });
            let (verdict, ahead) = match known {
                Some(ahead) => {
                    std::mem::swap(&mut self.samples, &mut self.ahead_samples);
                    (Verdict::Frame { header: ahead.header, wide_side: false, length: ahead.length }, None)
                }
                None => {
                    let Self { input, samples, ahead_samples, wide, .. } = self;
                    let ahead_samples = look_ahead.then_some(ahead_samples);
                    judge_frame(input.data(), at_eof, &context, samples, wide, ahead_samples, portable)
                }
            };
            match verdict {
                Verdict::Frame { header, wide_side, length } => {
                    self.ahead = ahead.map(|ahead| Ahead { offset: start + length as u64, ..ahead });
                    self.input.consume(length);
                    // Be ready for frames a little larger than the largest so far.
                    self.want = self.want.max((length + length / 4 + 64).min(MAX_FRAME_BYTES + 64));
                    return Ok(Some(RawFrame { header, wide_side, offset: start }));
                }
                Verdict::Reject { kind, resume, header_was_good } => {
                    if let Some(kind) = kind {
                        self.report(kind, start);
                    }
                    if header_was_good {
                        // The end of libFLAC's read_frame_.
                        self.error_has_been_sent = false;
                    }
                    self.input.consume(resume);
                    first = true;
                    need = 0;
                }
                Verdict::NeedMore(bytes) => need = bytes,
                Verdict::EndOfStream => {
                    self.input.consume(usize::MAX);
                    return Ok(None);
                }
            }
        }
    }

    /// Drops a frame that parsed but turned out to be bad, and goes back to just after its sync
    /// code to search on, as libFLAC does.
    fn reject(&mut self, kind: FrameErrorKind, raw: &RawFrame) {
        self.report(kind, raw.offset);
        self.error_has_been_sent = false;
        self.input.rewind_to(raw.offset + 2);
    }

    /// The bookkeeping for a good frame (the end of libFLAC's read_frame_ and the start of
    /// write_audio_frame_to_client_).
    fn accept(&mut self, header: &FrameHeader) {
        if header.next_fixed_block_size != 0 {
            self.fixed_block_size = header.next_fixed_block_size;
        }
        self.last_channels = header.channels;
        self.last_bits_per_sample = header.bits_per_sample;
        self.samples_decoded = header.sample_number.wrapping_add(u64::from(header.blocksize));
        self.last_frame = Some(*header);
        self.frames_decoded += 1;
    }

    /// True if frames are missing between the last good frame and this one.
    fn is_after_gap(&self, header: &FrameHeader) -> bool {
        !self.is_seeking
            && self.last_frame.is_some_and(|last| {
                last.sample_number.wrapping_add(u64::from(last.blocksize)) < header.sample_number
            })
    }

    /// Finishes a parsed frame in the sample buffers (decorrelation, range check) and queues it,
    /// with silence before it if frames went missing. False if the frame had to be dropped.
    fn finish_into_pending(&mut self, raw: RawFrame) -> bool {
        let header = raw.header;
        let blocksize = header.blocksize as usize;
        let total = blocksize * header.channels as usize;
        let wide = if raw.wide_side { self.wide.get(..blocksize) } else { None };
        let Some(planes) = self.samples.get_mut(..total) else { return false };
        if !output::finish_planar(planes, blocksize, header.assignment, wide, header.bits_per_sample) {
            self.reject(FrameErrorKind::OutOfBounds, &raw);
            return false;
        }

        if self.is_after_gap(&header) {
            // "Send an error that we lost sync, but only in case no error has been sent yet.
            // This is the case if exactly one or more frames are missing".
            if !self.error_has_been_sent {
                self.report(FrameErrorKind::MissingFrame, raw.offset);
            }
            if let Some(last) = self.last_frame {
                // libFLAC fills the gap only between frames of the same format, and limits the
                // repair "to not unexpectedly create enormous files when one of the headers was
                // corrupt after all".
                if last.sample_rate == header.sample_rate
                    && last.channels == header.channels
                    && last.bits_per_sample == header.bits_per_sample
                    && last.blocksize >= 16
                {
                    let last_end = last.sample_number.wrapping_add(u64::from(last.blocksize));
                    let needed = header.sample_number.wrapping_sub(last_end) as u32;
                    let needed = needed.min(5 * last.sample_rate).min(50 * last.blocksize);
                    self.silence = Some(SilenceRun {
                        next_sample: last_end,
                        blocksize: last.blocksize,
                        remaining: needed,
                        channels: last.channels,
                        bits_per_sample: last.bits_per_sample,
                        sample_rate: last.sample_rate,
                    });
                }
            }
        }
        self.error_has_been_sent = false;
        self.accept(&header);

        // After a failed seek, the frame that was waiting is decoded again and cut as before.
        let mut skip = 0;
        if let Some(target) = self.trim_to.take() {
            let offset = target.wrapping_sub(header.sample_number);
            if offset < u64::from(header.blocksize) {
                skip = offset as u32;
            }
        }
        self.pending = Some(Pending { header, skip });
        self.pending_offset = raw.offset;
        true
    }

    /// Adds a block to the running MD5.
    fn hash_planes(md5: &mut Md5, packed: &mut Vec<u8>, planes: &[&[i32]], bits_per_sample: u32) {
        output::pack_for_md5(packed, planes, (bits_per_sample as usize + 7) / 8);
        md5.update(packed);
    }

    /// Produces the next block: silence that is due, the frame that is waiting, or a newly
    /// decoded frame. With `sink`, the block is appended there as interleaved samples.
    fn step(&mut self, mut sink: Option<(&mut Vec<i32>, Justify)>) -> Result<Option<Delivered>> {
        loop {
            // Silence standing in for lost frames comes before the frame that revealed the gap.
            if let Some(run) = self.silence.as_mut() {
                if run.remaining > 0 {
                    let samples = run.blocksize.min(run.remaining);
                    let info = BlockInfo {
                        first_sample: run.next_sample,
                        samples,
                        channels: run.channels,
                        bits_per_sample: run.bits_per_sample,
                        sample_rate: run.sample_rate,
                    };
                    run.next_sample += u64::from(samples);
                    run.remaining -= samples;
                    let count = samples as usize * info.channels as usize;
                    if let Some(md5) = self.md5.as_mut() {
                        self.packed.clear();
                        self.packed.resize(count * ((info.bits_per_sample as usize + 7) / 8), 0);
                        md5.update(&self.packed);
                    }
                    return Ok(Some(match sink.as_mut() {
                        Some((out, _)) => {
                            out.resize(out.len() + count, 0);
                            Delivered::Appended(info)
                        }
                        None => {
                            if self.silence_samples.len() < samples as usize {
                                self.silence_samples.resize(samples as usize, 0);
                            }
                            Delivered::Silence(info)
                        }
                    }));
                }
                self.silence = None;
            }

            if let Some(pending) = self.pending.take() {
                let header = pending.header;
                let stride = header.blocksize as usize;
                let skip = (pending.skip as usize).min(stride);
                let info = BlockInfo {
                    first_sample: header.sample_number.wrapping_add(skip as u64),
                    samples: (stride - skip) as u32,
                    channels: header.channels,
                    bits_per_sample: header.bits_per_sample,
                    sample_rate: header.sample_rate,
                };
                if self.md5.is_some() || sink.is_some() {
                    let mut planes: [&[i32]; 8] = [&[]; 8];
                    let channels = (header.channels as usize).min(8);
                    for (plane, whole) in planes.iter_mut().zip(self.samples.chunks_exact(stride.max(1))).take(channels) {
                        *plane = &whole[skip..];
                    }
                    let planes = &planes[..channels];
                    if let Some(md5) = self.md5.as_mut() {
                        Self::hash_planes(md5, &mut self.packed, planes, header.bits_per_sample);
                    }
                    if let Some((out, justify)) = sink.as_mut() {
                        output::interleave(out, planes, shift_for(*justify, header.bits_per_sample));
                        return Ok(Some(Delivered::Appended(info)));
                    }
                }
                return Ok(Some(Delivered::Frame { info, skip, stride }));
            }

            if self.finished {
                return Ok(None);
            }
            let Some(raw) = self.read_frame()? else {
                self.finished = true;
                if let Some(md5) = self.md5.take() {
                    self.md5_matches = Some(md5.finalize() == self.stream_info.md5);
                }
                if self.frames_decoded == 0 && self.input.position() > self.audio_start {
                    return Err(Error::Decode("the stream holds no frame that can be decoded"));
                }
                return Ok(None);
            };

            // The common case for interleaved stereo: finish the frame straight into the
            // caller's vector, one pass over the two channels.
            let header = raw.header;
            if let Some((out, justify)) = sink.as_mut() {
                if header.channels == 2
                    && !raw.wide_side
                    && self.trim_to.is_none()
                    && !self.is_after_gap(&header)
                {
                    let blocksize = header.blocksize as usize;
                    let shift = shift_for(*justify, header.bits_per_sample);
                    let start = out.len();
                    let finished = match self.samples.get(..2 * blocksize) {
                        Some(planes) => {
                            let (first, second) = planes.split_at(blocksize);
                            output::finish_stereo_interleaved(
                                out,
                                first,
                                second,
                                header.assignment,
                                header.bits_per_sample,
                                shift,
                                self.options.portable_code_only,
                            )
                        }
                        None => false,
                    };
                    if !finished {
                        self.reject(FrameErrorKind::OutOfBounds, &raw);
                        continue;
                    }
                    if let Some(md5) = self.md5.as_mut() {
                        let bytes = (header.bits_per_sample as usize + 7) / 8;
                        output::pack_interleaved_for_md5(&mut self.packed, &out[start..], bytes, shift);
                        md5.update(&self.packed);
                    }
                    self.error_has_been_sent = false;
                    self.accept(&header);
                    return Ok(Some(Delivered::Appended(BlockInfo {
                        first_sample: header.sample_number,
                        samples: header.blocksize,
                        channels: 2,
                        bits_per_sample: header.bits_per_sample,
                        sample_rate: header.sample_rate,
                    })));
                }
            }
            // Everything else is finished in place and handed out by the code above.
            self.finish_into_pending(raw);
        }
    }
}

impl<R: Read + Seek> Decoder<R> {
    /// Moves to a sample: the next block starts exactly at `sample`.
    ///
    /// The seek table is used when the stream has one; otherwise, and between seek points, the
    /// frame is found by probing the stream as libFLAC does. The frame that holds the sample is
    /// decoded and its earlier samples are dropped.
    ///
    /// Seeking at or past the end of the stream, or in a stream too damaged to find the frame,
    /// is an [`Error::Seek`]; the decoder is then where it was before the call.
    pub fn seek(&mut self, sample: u64) -> Result<()> {
        let total_samples = if self.has_stream_info { self.stream_info.total_samples } else { 0 };
        if total_samples > 0 && sample >= total_samples {
            return Err(Error::Seek("the sample is past the end of the stream"));
        }
        let stream_length = match self.stream_length {
            Some(length) => length,
            None => {
                let length = self.input.stream_length()?;
                self.stream_length = Some(length);
                length
            }
        };

        // What is needed to get back here if the seek fails.
        let was_at = self.position();
        let had_block_waiting = self.pending.is_some() || self.trim_to.is_some();
        let resume_offset = if had_block_waiting { self.pending_offset } else { self.input.position() };
        let saved = (self.samples_decoded, self.last_frame, self.finished);
        let silence = self.silence.take();

        // "turn off md5 checking if a seek is attempted"
        self.md5 = None;
        self.ahead = None;
        self.trim_to = None;
        self.is_seeking = true;
        let outcome = self.seek_to_absolute_sample(stream_length, sample);
        self.is_seeking = false;
        self.silence = None;
        self.trim_to = None;
        match outcome {
            Ok(Some(pending)) => {
                self.pending = Some(pending);
                self.finished = false;
                Ok(())
            }
            failure => {
                self.pending = None;
                self.silence = silence;
                self.input.seek_to(resume_offset)?;
                if had_block_waiting {
                    // The block that was waiting is decoded again when it is asked for.
                    self.pending_offset = resume_offset;
                    self.samples_decoded = 0;
                    self.last_frame = None;
                    self.finished = false;
                    self.trim_to = Some(was_at);
                } else {
                    (self.samples_decoded, self.last_frame, self.finished) = saved;
                }
                failure?;
                Err(Error::Seek("no frame holding the sample could be found"))
            }
        }
    }

    /// libFLAC's `seek_to_absolute_sample_`. `Ok(None)` is libFLAC's seek error.
    fn seek_to_absolute_sample(&mut self, stream_length: u64, target: u64) -> Result<Option<Pending>> {
        let first_frame_offset = self.first_frame_offset;
        let info = &self.stream_info;
        let total_samples = if self.has_stream_info { info.total_samples } else { 0 };
        let (min_blocksize, max_blocksize) = (info.min_blocksize, info.max_blocksize);
        let (min_framesize, max_framesize) = (info.min_framesize, info.max_framesize);
        // "take these from the current frame in case they've changed mid-stream"
        let channels = if self.last_channels != 0 { self.last_channels } else { info.channels };
        let bits = if self.last_bits_per_sample != 0 { self.last_bits_per_sample } else { info.bits_per_sample };

        // "we are just guessing here"
        let mut approx_bytes_per_frame: u32 = if max_framesize > 0 {
            (max_framesize.wrapping_add(min_framesize)) / 2 + 1
        } else if min_blocksize == max_blocksize && min_blocksize > 0 {
            min_blocksize.wrapping_mul(channels).wrapping_mul(bits) / 8 + 64
        } else {
            4096u32.wrapping_mul(channels).wrapping_mul(bits) / 8 + 64
        };

        // The bounds of the search, first from where the decoder stands...
        let mut lower_bound = first_frame_offset;
        let mut lower_bound_sample = 0u64;
        let mut upper_bound = stream_length;
        let mut upper_bound_sample = if total_samples > 0 { total_samples } else { target };
        // Without a total the upper sample bound is a guess ("estimate it") until something
        // real replaces it. libFLAC treats the guess as a bound all the same, and so fails to
        // find some samples near the end of such streams, or crawls to them a frame at a
        // time. Here the guess is known for one: see the three places below that use this.
        let mut upper_sample_known = total_samples > 0;
        if !self.finished && self.samples_decoded != 0 {
            if target < self.samples_decoded {
                upper_bound = self.input.position();
                upper_bound_sample = self.samples_decoded;
                upper_sample_known = true;
            } else {
                lower_bound = self.input.position();
                lower_bound_sample = self.samples_decoded;
            }
        }

        // ...then from the seek table. Points with no samples or past the end are ignored, "to
        // protect against invalid seek tables".
        if let Some(MetadataBlock::SeekTable(points)) = self.seek_table.and_then(|i| self.metadata.get(i)) {
            let usable = |p: &&SeekPoint| {
                p.sample_number != SEEKPOINT_PLACEHOLDER
                    && p.frame_samples > 0
                    && (total_samples == 0 || p.sample_number < total_samples)
            };
            let mut new_lower = (lower_bound, lower_bound_sample);
            let mut new_upper = (upper_bound, upper_bound_sample);
            let mut point_above = false;
            if let Some(p) = points.iter().rev().filter(usable).find(|p| p.sample_number <= target) {
                new_lower = (first_frame_offset.wrapping_add(p.stream_offset), p.sample_number);
            }
            if let Some(p) = points.iter().filter(usable).find(|p| p.sample_number > target) {
                new_upper = (first_frame_offset.wrapping_add(p.stream_offset), p.sample_number);
                point_above = true;
            }
            // "final protection against unsorted seek tables; keep original values if bogus"
            if new_upper.0 >= new_lower.0 {
                (lower_bound, lower_bound_sample) = new_lower;
                (upper_bound, upper_bound_sample) = new_upper;
                upper_sample_known |= point_above;
            }
        }

        // The two can be equal when the total is unknown and the target is 0 or the last seek
        // point (the loop below moves the guess up), or when the stream is corrupt.
        if upper_bound_sample == lower_bound_sample && upper_sample_known {
            return Ok(None);
        }

        let mut first_seek = true;
        let mut seek_from_lower_bound = false;
        for _ in 0..MAX_SEEK_PROBES {
            // While the upper sample bound is a guess, keep it above everything known to be
            // in the stream, as libFLAC does once before its loop ("it does not hurt to move
            // upper_bound_sample up by 1").
            if !upper_sample_known && upper_bound_sample <= lower_bound_sample.max(target) {
                upper_bound_sample = lower_bound_sample.max(target).saturating_add(1);
            }
            if lower_bound_sample >= upper_bound_sample
                || lower_bound > upper_bound
                || upper_bound >= i64::MAX as u64
                || target > upper_bound_sample
            {
                return Ok(None);
            }
            // Guess the place by interpolation, and back off by a frame.
            let mut pos = if seek_from_lower_bound {
                lower_bound as i64
            } else {
                let fraction = target.wrapping_sub(lower_bound_sample) as f64
                    / (upper_bound_sample - lower_bound_sample) as f64;
                (lower_bound as i64)
                    .wrapping_add((fraction * (upper_bound - lower_bound) as f64) as i64)
                    .wrapping_sub(i64::from(approx_bytes_per_frame))
            };
            if pos >= upper_bound as i64 {
                pos = upper_bound as i64 - 1;
            }
            if pos < lower_bound as i64 {
                pos = lower_bound as i64;
            }
            self.input.seek_to(pos as u64)?;
            // FLAC__stream_decoder_flush.
            self.samples_decoded = 0;
            self.last_frame = None;
            self.finished = false;
            self.pending = None;
            self.silence = None;
            self.unparseable_frame_count = 0;
            self.seek_aborted = false;

            // Decode the next good frame from there.
            let header = loop {
                let Some(raw) = self.read_frame()? else { break None };
                let header = raw.header;
                if self.finish_into_pending(raw) {
                    break Some(header);
                }
            };
            self.pending = None;
            let Some(header) = header else {
                if !upper_sample_known
                    && !self.seek_aborted
                    && self.input.at_eof()
                    && !seek_from_lower_bound
                    && pos > lower_bound as i64
                {
                    // Nothing between the guess and the end of the stream: the probe landed
                    // inside the last frame. Step back further to find it.
                    approx_bytes_per_frame = approx_bytes_per_frame.saturating_mul(2).max(16);
                    continue;
                }
                if !self.seek_aborted && self.input.at_eof() && !seek_from_lower_bound {
                    // "decoder has hit end of stream while processing corrupt frame. To remedy
                    // this, try decoding a frame at the lower bound so the seek after that
                    // hopefully ends up somewhere else"
                    seek_from_lower_bound = true;
                    continue;
                }
                return Ok(None);
            };
            seek_from_lower_bound = false;

            let this_frame_sample = header.sample_number;
            let next_frame_sample = this_frame_sample.wrapping_add(u64::from(header.blocksize));
            if this_frame_sample <= target && target < next_frame_sample {
                return Ok(Some(Pending { header, skip: (target - this_frame_sample) as u32 }));
            }

            if next_frame_sample >= upper_bound_sample && !first_seek && upper_sample_known {
                if pos == lower_bound as i64 {
                    // "can't move back any more than the first frame, something is fatally wrong"
                    return Ok(None);
                }
                // "our last move backwards wasn't big enough, try again"
                approx_bytes_per_frame =
                    if approx_bytes_per_frame != 0 { approx_bytes_per_frame.wrapping_mul(2) } else { 16 };
                continue;
            }
            // "allow one seek over upper bound, so we can get a correct upper_bound_sample for
            // streams with unknown total_samples"
            first_seek = false;

            // "make sure we are not seeking in corrupted stream"
            if this_frame_sample < lower_bound_sample {
                return Ok(None);
            }

            // Narrow the search.
            let decode_position = self.input.position();
            if target < this_frame_sample {
                upper_bound_sample = next_frame_sample;
                upper_bound = decode_position;
                upper_sample_known = true;
            } else {
                lower_bound_sample = next_frame_sample;
                lower_bound = decode_position;
            }
            approx_bytes_per_frame =
                (2u64.wrapping_mul(decode_position.wrapping_sub(pos as u64)) / 3).wrapping_add(16) as u32;
        }
        Ok(None)
    }
}

/// Position of the first sync code in `data`: 0xff followed by 0xf8 or 0xf9.
#[inline]
fn find_sync(data: &[u8]) -> Option<usize> {
    let mut from = 0;
    loop {
        let at = from + data.get(from..)?.iter().position(|&b| b == 0xff)?;
        match data.get(at + 1) {
            Some(&next) if next >> 1 == 0x7c => return Some(at),
            Some(_) => from = at + 1,
            None => return None,
        }
    }
}

/// Parses the frame at the start of `data` (which begins with a sync code) into the sample
/// buffers and checks its CRC-16.
///
/// With `ahead_samples`, the frame that follows in `data` is decoded as well, if it is all
/// there and sound, into that buffer: the predictions of the two frames are then undone
/// together, which is quicker than one after the other (see [`frame::undo_predictions`]). It
/// comes back as an [`Ahead`] with an offset counted from the start of `data`. Nothing is
/// decided about that frame here; whatever is wrong with it is found when its turn comes.
fn judge_frame(
    data: &[u8],
    at_eof: bool,
    context: &HeaderContext,
    samples: &mut Vec<i32>,
    wide: &mut Vec<i64>,
    ahead_samples: Option<&mut Vec<i32>>,
    portable: bool,
) -> (Verdict, Option<Ahead>) {
    let header = match frame::parse_header(data, context) {
        HeaderOutcome::Header(header) => header,
        // The stream ending inside a header ends decoding in libFLAC.
        HeaderOutcome::Truncated if at_eof => return (Verdict::EndOfStream, None),
        HeaderOutcome::Truncated => return (Verdict::NeedMore(MAX_HEADER_LENGTH), None),
        HeaderOutcome::Bad { kind, resume } => {
            return (Verdict::Reject { kind: Some(kind), resume, header_was_good: false }, None)
        }
    };
    // libFLAC resumes its search after a bad frame at the third byte after the sync code; the
    // byte it passes over cannot start a sync code, since the header was accepted.
    let reject = |kind: Option<FrameErrorKind>| (Verdict::Reject { kind, resume: 2, header_was_good: true }, None);

    let blocksize = header.blocksize as usize;
    let total = blocksize * header.channels as usize;
    if samples.len() < total {
        samples.resize(total, 0);
    }
    if header.bits_per_sample == 32 && header.assignment != Assignment::Independent && wide.len() < blocksize {
        wide.resize(blocksize, 0);
    }

    let limit = frame_byte_limit(&header);
    let usable = data.len().min(limit);
    // Too few bytes: wait for more, unless there are none to come or the frame has had its due.
    let too_short = |have: usize| {
        if have >= limit {
            // libFLAC would read on. Nothing valid is this long.
            reject(Some(FrameErrorKind::LostSync))
        } else if at_eof {
            // The stream ends inside the frame. libFLAC then searches what is left of it.
            reject(None)
        } else {
            (Verdict::NeedMore((have * 2).max(4096).min(limit)), None)
        }
    };

    let subframe_data = &data[header.length..usable];
    let bits = match frame::read_subframes(subframe_data, &header, &mut samples[..total], wide, portable) {
        Ok(bits) => bits,
        Err(Fault::Truncated) => return too_short(usable),
        Err(Fault::Bad(kind)) => return reject(Some(kind)),
    };
    let crc_at = header.length + bits.length;
    let Some(crc_bytes) = data.get(crc_at..crc_at + 2) else {
        return if at_eof { reject(None) } else { (Verdict::NeedMore(crc_at + 2), None) };
    };
    let crc = if portable { crc16_portable(&data[..crc_at]) } else { crc16(&data[..crc_at]) };
    if crc != u16::from_be_bytes([crc_bytes[0], crc_bytes[1]]) {
        return reject(Some(FrameErrorKind::CrcMismatch));
    }
    let length = crc_at + 2;

    // The frame is good. Is the next one there to share the second pass? It will be parsed
    // knowing what accepting this frame teaches the decoder: the stream's fixed block size.
    let mut ahead = None;
    if let Some(ahead_samples) = ahead_samples {
        let mut context = *context;
        if header.next_fixed_block_size != 0 {
            context.fixed_block_size = header.next_fixed_block_size;
        }
        if let Some((next, next_bits)) = read_ahead(&data[length..], &context, ahead_samples, portable) {
            let next_total = next.header.blocksize as usize * next.header.channels as usize;
            if let Some(next_samples) = ahead_samples.get_mut(..next_total) {
                ahead = Some((Ahead { offset: length as u64, ..next }, next_bits, next_samples));
            }
        }
    }
    let frame = ReadFrame { bits: &bits, samples: &mut samples[..total] };
    match ahead {
        Some((next, next_bits, next_samples)) => {
            let next_frame = ReadFrame { bits: &next_bits, samples: next_samples };
            let wide_side = frame::undo_predictions(frame, Some(next_frame), wide, portable);
            (Verdict::Frame { header, wide_side, length }, Some(next))
        }
        None => {
            let wide_side = frame::undo_predictions(frame, None, wide, portable);
            (Verdict::Frame { header, wide_side, length }, None)
        }
    }
}

/// The first pass over the frame at the start of `data`, if there is a whole sound frame
/// there that makes no use of the buffer for 33-bit samples: its header, its bits read into
/// `samples`, its CRC-16 checked. `None` otherwise, whatever the reason.
fn read_ahead(
    data: &[u8],
    context: &HeaderContext,
    samples: &mut Vec<i32>,
    portable: bool,
) -> Option<(Ahead, frame::FrameBits)> {
    if find_sync(data.get(..2)?) != Some(0) {
        return None;
    }
    let HeaderOutcome::Header(header) = frame::parse_header(data, context) else { return None };
    if header.bits_per_sample == 32 && header.assignment != Assignment::Independent {
        return None;
    }
    let total = header.blocksize as usize * header.channels as usize;
    if samples.len() < total {
        samples.resize(total, 0);
    }
    let usable = data.len().min(frame_byte_limit(&header));
    let subframe_data = data.get(header.length..usable)?;
    let bits = frame::read_subframes(subframe_data, &header, &mut samples[..total], &mut [], portable).ok()?;
    let crc_at = header.length + bits.length;
    let crc_bytes = data.get(crc_at..crc_at + 2)?;
    let crc = if portable { crc16_portable(&data[..crc_at]) } else { crc16(&data[..crc_at]) };
    if crc != u16::from_be_bytes([crc_bytes[0], crc_bytes[1]]) {
        return None;
    }
    Some((Ahead { offset: 0, context: *context, header, length: crc_at + 2 }, bits))
}
