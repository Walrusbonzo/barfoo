// Written for this crate. The rules for absorbing a change of size in padding follow libFLAC
// (chain_prepare_for_write_ in src/libFLAC/metadata_iterators.c), and the layout of the blocks
// follows include/FLAC/format.h.
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! Editing the metadata of an existing FLAC file: tags, pictures and padding.
//!
//! This does the work of the `metaflac` program for a caller that looks after the file itself.
//! Nothing here takes a path: [`Metadata::read`] takes a reader, [`write_in_place`] a file
//! open for reading and writing, and [`write_copy`] a reader for the original and a writer for
//! the new file.
//!
//! ```no_run
//! use crate::flac::metadata_edit::{fits_in_place, write_copy, write_in_place, Metadata, Padding};
//! # fn main() -> crate::flac::Result<()> {
//! let mut file = std::fs::OpenOptions::new().read(true).write(true).open("a.flac")?;
//! let mut meta = Metadata::read(&mut file)?;
//! meta.replace_tags(&["TITLE"], &[("TITLE", "A new title")])?;
//! if fits_in_place(&meta, Padding::Use) {
//!     write_in_place(&mut file, &meta, Padding::Use)?;
//! } else {
//!     let mut out = std::io::BufWriter::new(std::fs::File::create("a.flac.tmp")?);
//!     write_copy(&mut file, &meta, Padding::Use, &mut out)?;
//!     // ... then put the new file in the place of the old one.
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # What is kept
//!
//! - The audio frames, everything before the `fLaC` marker (ID3v2 tags) and everything after
//!   the last frame (an ID3v1 tag, say) are copied byte for byte, or in place never written.
//! - A block that the caller does not replace keeps its bytes and its place in the order:
//!   stream info with its MD5, seek table, cue sheet, application blocks, pictures and blocks
//!   of unknown types. But for the stream info, their bodies are not parsed, and not even read
//!   until they have to be copied. The one bit of such a block that can change is the last-block flag in its header.
//! - A seek table gives offsets from the first frame, so it stays right when the audio moves.
//! - Comments are bytes here, not text. One that is not changed keeps its bytes, valid UTF-8
//!   or not.
//!
//! # What is refused
//!
//! Anything that cannot be read with certainty is an error, and every such error comes before
//! the first byte is written: no `fLaC` marker where it must be, a malformed ID3v2 tag in front
//! of it, metadata that runs past the end of the file, a first block that is not a 34-byte
//! stream info, block type 127 (which the format forbids), something other than a frame after
//! the last block, a comment block that does not parse exactly when it is the one being edited,
//! and a block over 2^24 - 1 bytes on the way out. Lengths read from the file are never used
//! to size an allocation before the bytes are there.
//!
//! # If writing fails
//!
//! [`write_copy`] only reads the original, so a failure costs nothing but the partial copy.
//! Prefer it, with a rename at the end, where a file must never be seen half-edited.
//!
//! [`write_in_place`] cannot be undone by this module, so it says what it knows:
//! [`InPlaceError::file_modified`] is false when the failure came before the first write (the
//! file is as it was) and true otherwise. In the second case:
//!
//! - Only bytes between the end of the `fLaC` marker and the first frame can have changed.
//!   The audio, anything in front of the marker and anything behind the audio were not
//!   written. The file's length is unchanged.
//! - Inside that region the block headers are written before the block bodies, and in an
//!   order that keeps the chain of blocks walkable for as long as possible: first the new
//!   headers that land inside the body of an old block (nothing reads them there yet), then
//!   the one header at which the old and the new layout part (a single four-byte write, which
//!   switches the file from the old chain to the new), then the bodies from front to back.
//!   So in the usual cases (a comment block that grows or shrinks against padding, blocks
//!   removed and replaced by padding) a reader finds the audio at every moment, and what an
//!   interruption leaves is a block or two with a mixture of old and new content: tags that
//!   are garbled or fail to parse. Only when a new header overlaps an old one without being
//!   in the same place (blocks other than padding that had to move by one to three bytes) is
//!   there a short time in which the chain itself is broken: such headers are written straight
//!   after the switch, before any body.
//! - To repair such a file, read the frames from the offset [`Metadata::audio_offset`] gave
//!   (it has not moved) or rewrite the metadata from what the caller knows. The stream info
//!   block is at the front and is not rewritten unless the caller replaced it.
//!
//! This module calls `flush` on the writer at the end but cannot sync a file to the disk; that
//! is for the caller.

use std::io::{self, Read, Seek, SeekFrom, Write};

use super::encoder::VENDOR_STRING;
use super::error::{Error, Result};
use super::format::{
    BLOCK_PADDING, BLOCK_STREAMINFO, BLOCK_VORBIS_COMMENT, MAX_BLOCK_LENGTH, STREAMINFO_LENGTH, STREAM_MARKER,
};
use super::metadata_write::vorbiscomment_entry_is_legal;

/// Length of a metadata block header.
const HEADER_LENGTH: u64 = 4;
/// Block type 127 is forbidden: its header would look like the start of a frame.
const BLOCK_TYPE_INVALID: u8 = 127;
/// How much is copied at a time.
const CHUNK: usize = 64 * 1024;

const TRUNCATED: Error = Error::Metadata("the file ends inside the metadata");
const CHANGED: Error = Error::Metadata("the file is not as it was when its metadata was read");
const BAD_COMMENTS: Error = Error::Metadata("the comment block is malformed");
const TOO_LONG: Error = Error::Metadata("a metadata block would be longer than 16777215 bytes");
const NO_FIT: Error = Error::Metadata("the edited metadata does not fit in place");

/// One metadata block: its type and its body, without the four-byte header.
///
/// The body of a block read from a file stays in the file until it is needed, except for
/// stream info and comment blocks, which [`Metadata::read`] loads. Padding has no stored body
/// at all, only a length. A block cannot be changed, only replaced by a new one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawBlock {
    block_type: u8,
    /// Body length of a block whose body is not in `body`.
    length: u32,
    /// The body, when it is in memory.
    body: Option<Vec<u8>>,
    /// Where the body is in the file the block was read from, for as long as the block is
    /// what was read.
    origin: Option<u64>,
}

impl RawBlock {
    /// A new block with this body. The type is the low seven bits of `block_type` (see the
    /// `BLOCK_` constants in [`format`](super::format)). For [`BLOCK_PADDING`] only the
    /// length of `body` is used: padding is written as zeros.
    pub fn new(block_type: u8, body: Vec<u8>) -> RawBlock {
        let block_type = block_type & 0x7f;
        if block_type == BLOCK_PADDING {
            // A length that does not fit is refused when writing, like any block too long.
            let length = u32::try_from(body.len()).unwrap_or(u32::MAX);
            return RawBlock::padding(length);
        }
        RawBlock { block_type, length: 0, body: Some(body), origin: None }
    }

    /// A padding block of `length` bytes.
    pub fn padding(length: u32) -> RawBlock {
        RawBlock { block_type: BLOCK_PADDING, length, body: None, origin: None }
    }

    /// The block type code, 0 to 126.
    pub fn block_type(&self) -> u8 {
        self.block_type
    }

    /// Length of the body in bytes.
    pub fn len(&self) -> u64 {
        match &self.body {
            Some(body) => body.len() as u64,
            None => u64::from(self.length),
        }
    }

    /// True if the body is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The body, if it is in memory: always for stream info blocks, comment blocks and blocks
    /// made with [`RawBlock::new`]; never for padding. For the others see [`Self::read_body`].
    pub fn body(&self) -> Option<&[u8]> {
        self.body.as_deref()
    }

    /// The body, read from the file the block came from if it is not in memory. `file` must
    /// be the file that was given to [`Metadata::read`], unchanged since.
    pub fn read_body<R: Read + Seek>(&self, file: &mut R) -> Result<Vec<u8>> {
        if let Some(body) = &self.body {
            return Ok(body.clone());
        }
        let Some(offset) = self.origin else {
            return Ok(vec![0; self.length as usize]);
        };
        // The header in front of the body says whether this is still the same block.
        file.seek(SeekFrom::Start(offset - HEADER_LENGTH))?;
        let header = read_array::<4, _>(file).map_err(|e| eof_is(e, CHANGED))?;
        if header[0] & 0x7f != self.block_type || header_length(&header) != self.length {
            return Err(CHANGED);
        }
        read_body(file, self.length).map_err(|e| eof_is(e, CHANGED))
    }

    fn is_padding(&self) -> bool {
        self.block_type == BLOCK_PADDING
    }
}

/// The metadata blocks of a FLAC file, and where they were in it.
///
/// Edit [`Self::blocks`] directly or with the methods here, then hand the value to
/// [`write_in_place`] or [`write_copy`] together with the same file. The value describes the
/// file as it was read: after a successful [`write_in_place`] read it again before editing
/// further.
#[derive(Clone, Debug)]
pub struct Metadata {
    /// The blocks in file order. They may be removed, reordered and added to, as long as the
    /// first stays the stream info block. The last-block flag is not kept here: it is set on
    /// whichever block is written last.
    pub blocks: Vec<RawBlock>,
    marker_offset: u64,
    audio_offset: u64,
    /// Offset and bytes of every block header as read, in file order.
    original: Vec<(u64, [u8; 4])>,
}

/// What to do about padding when writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Padding {
    /// Keep the metadata the size it was when existing padding allows it, so that the audio
    /// need not move:
    ///
    /// - If the blocks have grown, the difference is taken from the padding blocks, the last
    ///   one first. A padding block is cut down, or removed when its body and header are
    ///   needed. (With several padding blocks of a few bytes each there are sizes that some
    ///   other choice of blocks would have reached and this one does not; the edit is then
    ///   reported as not fitting.)
    /// - If they have shrunk, the last padding block grows by the difference, wherever it is.
    ///   With no padding block, a new one is added at the end if there are at least the four
    ///   bytes its header takes.
    /// - Otherwise (not enough padding; one to three bytes left over and no padding block to
    ///   take them; a padding block that would pass 2^24 - 1 bytes) the blocks are written as
    ///   they are in [`Metadata::blocks`], padding included, and the metadata changes size:
    ///   [`fits_in_place`] is false.
    Use,
    /// Remove every padding block, then end the metadata with one padding block of exactly
    /// this many bytes (not counting its header). 0 means no padding block at all. Fits in
    /// place only if that happens to give the size the metadata had.
    Exact(u32),
}

/// Why [`write_in_place`] failed, and whether it had started to write.
#[derive(Debug)]
pub struct InPlaceError {
    pub error: Error,
    /// False: the failure came before anything was written, and the file is as it was.
    /// True: at least one write was attempted. See the [module documentation](self) for what
    /// the file can look like then.
    pub file_modified: bool,
}

impl std::fmt::Display for InPlaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.file_modified {
            write!(f, "{} (the metadata was partly written)", self.error)
        } else {
            write!(f, "{} (nothing was written)", self.error)
        }
    }
}

impl std::error::Error for InPlaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<InPlaceError> for Error {
    fn from(e: InPlaceError) -> Error {
        e.error
    }
}

impl Metadata {
    /// Reads the metadata of the FLAC file `file`, from offset 0 of the reader. The audio is
    /// not read, and of the metadata only the block headers, the stream info and the comment
    /// blocks are: other bodies are skipped with a seek.
    pub fn read<R: Read + Seek>(file: &mut R) -> Result<Metadata> {
        let file_length = file.seek(SeekFrom::End(0))?;
        let marker_offset = find_marker(file)?;
        let mut position = marker_offset + STREAM_MARKER.len() as u64;
        let mut blocks = Vec::new();
        let mut original = Vec::new();
        loop {
            file.seek(SeekFrom::Start(position))?;
            let header = read_array::<4, _>(file).map_err(|e| eof_is(e, TRUNCATED))?;
            let block_type = header[0] & 0x7f;
            let length = header_length(&header);
            let body_offset = position + HEADER_LENGTH;
            let end = body_offset + u64::from(length);
            if block_type == BLOCK_TYPE_INVALID {
                return Err(Error::Metadata("a metadata block has the forbidden type 127"));
            }
            if end > file_length {
                return Err(TRUNCATED);
            }
            if blocks.is_empty() && (block_type != BLOCK_STREAMINFO || length as usize != STREAMINFO_LENGTH) {
                return Err(Error::Metadata("the first metadata block is not a 34-byte stream info block"));
            }
            let block = if block_type == BLOCK_PADDING {
                RawBlock::padding(length)
            } else if block_type == BLOCK_STREAMINFO || block_type == BLOCK_VORBIS_COMMENT {
                let body = read_body(file, length).map_err(|e| eof_is(e, TRUNCATED))?;
                RawBlock { block_type, length: 0, body: Some(body), origin: Some(body_offset) }
            } else {
                RawBlock { block_type, length, body: None, origin: Some(body_offset) }
            };
            blocks.push(block);
            original.push((position, header));
            position = end;
            if header[0] & 0x80 != 0 {
                break;
            }
        }
        // What follows the last block must be a frame, or nothing (a stream without audio).
        // Anything else means the last-block flag, or a length, is not to be believed.
        if position != file_length {
            file.seek(SeekFrom::Start(position))?;
            let sync = read_array::<2, _>(file)
                .map_err(|e| eof_is(e, Error::Metadata("no audio frame follows the metadata")))?;
            if sync[0] != 0xff || sync[1] & 0xfe != 0xf8 {
                return Err(Error::Metadata("no audio frame follows the metadata"));
            }
        }
        Ok(Metadata { blocks, marker_offset, audio_offset: position, original })
    }

    /// Offset in the file of the `fLaC` marker: 0 unless ID3v2 tags come first.
    pub fn marker_offset(&self) -> u64 {
        self.marker_offset
    }

    /// Offset in the file, as it was read, of the first audio frame: the end of the metadata.
    pub fn audio_offset(&self) -> u64 {
        self.audio_offset
    }

    /// Total length of the bodies of the padding blocks.
    pub fn padding(&self) -> u64 {
        self.blocks.iter().filter(|b| b.is_padding()).map(RawBlock::len).sum()
    }

    /// The comments of the first comment block, each the raw bytes of `NAME=value`, in stored
    /// order. Empty if there is no comment block. An error if the block is malformed.
    pub fn comments(&self) -> Result<Vec<Vec<u8>>> {
        match self.comment_block()? {
            Some((_, body)) => Ok(parse_comments(body)?.1.into_iter().map(<[u8]>::to_vec).collect()),
            None => Ok(Vec::new()),
        }
    }

    /// The vendor string of the first comment block, if there is one.
    pub fn vendor(&self) -> Result<Option<Vec<u8>>> {
        match self.comment_block()? {
            Some((_, body)) => Ok(Some(parse_comments(body)?.0.to_vec())),
            None => Ok(None),
        }
    }

    /// Replaces the comments of the first comment block with `comments`, each the bytes of
    /// `NAME=value`, written as given. The vendor string is kept. If there is no comment
    /// block, one is added after the last block that is not padding, with this crate's vendor
    /// string, unless `comments` is empty: then there is nothing to store and no block is
    /// made. An error, and no change, if the existing block is malformed or the new one would
    /// be too long.
    ///
    /// The comments are not checked: this is the way to write back what [`Self::comments`]
    /// gave, whatever it holds. [`Self::replace_tags`] checks what it adds.
    pub fn set_comments<C: AsRef<[u8]>>(&mut self, comments: &[C]) -> Result<()> {
        let existing = self.comment_block()?;
        if existing.is_none() && comments.is_empty() {
            return Ok(());
        }
        let vendor = match existing {
            Some((_, body)) => parse_comments(body)?.0,
            None => VENDOR_STRING.as_bytes(),
        };
        let count = u32::try_from(comments.len()).map_err(|_| TOO_LONG)?;
        let total = comments.iter().try_fold(8 + vendor.len(), |n, c| {
            n.checked_add(4)?.checked_add(c.as_ref().len()).filter(|&n| n <= MAX_BLOCK_LENGTH)
        });
        let total = total.filter(|&n| n <= MAX_BLOCK_LENGTH).ok_or(TOO_LONG)?;
        let mut body = Vec::with_capacity(total);
        body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        body.extend_from_slice(vendor);
        body.extend_from_slice(&count.to_le_bytes());
        for c in comments {
            let c = c.as_ref();
            body.extend_from_slice(&(c.len() as u32).to_le_bytes());
            body.extend_from_slice(c);
        }
        match existing {
            // The same bytes: the block stays the one that is in the file.
            Some((_, old)) if old == body.as_slice() => {}
            Some((index, _)) => self.blocks[index] = RawBlock::new(BLOCK_VORBIS_COMMENT, body),
            None => {
                let at = self.blocks.iter().rposition(|b| !b.is_padding()).map_or(0, |i| i + 1);
                self.blocks.insert(at, RawBlock::new(BLOCK_VORBIS_COMMENT, body));
            }
        }
        Ok(())
    }

    /// Removes every comment, keeping the comment block and its vendor string (what
    /// `metaflac --remove-all-tags` does). Nothing happens if there is no comment block.
    pub fn clear_comments(&mut self) -> Result<()> {
        match self.comment_block()? {
            Some(_) => self.set_comments::<&[u8]>(&[]),
            None => Ok(()),
        }
    }

    /// Removes every comment whose field name is one of `remove`, compared without regard to
    /// ASCII case, then appends `NAME=value` for each pair of `add`, in order. All other
    /// comments keep their bytes and their order. This is
    /// `metaflac --remove-tag=NAME ... --set-tag=NAME=value ...`.
    ///
    /// A name in `add` is not removed first unless it is also in `remove`; give a name several
    /// times in `add` for a field with several values. A name must be printable ASCII (0x20
    /// to 0x7D) without `=`, and a value can't hold U+FFFE or U+FFFF; otherwise this is an error and
    /// nothing changes. With nothing to
    /// add and no comment block, no block is made.
    pub fn replace_tags(&mut self, remove: &[&str], add: &[(&str, &str)]) -> Result<()> {
        let mut added = Vec::with_capacity(add.len());
        for (name, value) in add {
            let mut entry = Vec::with_capacity(name.len() + 1 + value.len());
            entry.extend_from_slice(name.as_bytes());
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            if name.contains('=') || !vorbiscomment_entry_is_legal(&entry) {
                return Err(Error::Metadata("a tag name must be printable ASCII without '=', and its value can't hold U+FFFE or U+FFFF"));
            }
            added.push(entry);
        }
        let Some((_, body)) = self.comment_block()? else {
            return self.set_comments(&added);
        };
        let mut comments: Vec<&[u8]> = parse_comments(body)?.1;
        comments.retain(|c| {
            let name = c.iter().position(|&b| b == b'=').map(|n| &c[..n]);
            !name.is_some_and(|name| remove.iter().any(|r| name.eq_ignore_ascii_case(r.as_bytes())))
        });
        let comments: Vec<Vec<u8>> = comments.into_iter().map(<[u8]>::to_vec).chain(added).collect();
        self.set_comments(&comments)
    }

    /// Removes every block of this type (see the `BLOCK_` constants in
    /// [`format`](super::format)): `BLOCK_PICTURE` for the pictures, `BLOCK_VORBIS_COMMENT`
    /// for the comment block and its vendor string. For padding use [`Padding::Exact`].
    pub fn remove_type(&mut self, block_type: u8) {
        self.blocks.retain(|b| b.block_type != block_type);
    }

    /// The first comment block and its body.
    fn comment_block(&self) -> Result<Option<(usize, &[u8])>> {
        let Some(index) = self.blocks.iter().position(|b| b.block_type == BLOCK_VORBIS_COMMENT) else {
            return Ok(None);
        };
        // Every comment block this module makes or reads has its body in memory.
        let body = self.blocks[index].body.as_deref().ok_or(BAD_COMMENTS)?;
        Ok(Some((index, body)))
    }

    /// Length of the metadata as it was read, block headers included.
    fn original_length(&self) -> u64 {
        self.audio_offset - self.marker_offset - STREAM_MARKER.len() as u64
    }

    /// The blocks as they will be written, after the padding rule, and whether they take the
    /// room the old ones had. An error if they cannot be written at all.
    fn plan(&self, padding: Padding) -> Result<(Vec<Planned<'_>>, bool)> {
        let first = self.blocks.first().ok_or(Error::Metadata("the stream info block is missing"))?;
        if first.block_type != BLOCK_STREAMINFO || first.len() != STREAMINFO_LENGTH as u64 {
            return Err(Error::Metadata("the first metadata block is not a 34-byte stream info block"));
        }
        let mut planned = Vec::with_capacity(self.blocks.len() + 1);
        for block in &self.blocks {
            if block.block_type >= BLOCK_TYPE_INVALID {
                return Err(Error::Metadata("a metadata block has the forbidden type 127"));
            }
            if block.len() > MAX_BLOCK_LENGTH as u64 {
                return Err(TOO_LONG);
            }
            let source = match (&block.body, block.origin) {
                _ if block.is_padding() => Source::Zeros,
                (Some(body), origin) => Source::Bytes(body, origin),
                (None, Some(offset)) => Source::InFile(offset),
                (None, None) => Source::Zeros,
            };
            planned.push(Planned { block_type: block.block_type, length: block.len() as u32, source });
        }
        let total = |planned: &[Planned]| planned.iter().map(|p| HEADER_LENGTH + u64::from(p.length)).sum::<u64>();
        let room = self.original_length();
        match padding {
            Padding::Exact(length) => {
                if length as usize > MAX_BLOCK_LENGTH {
                    return Err(TOO_LONG);
                }
                planned.retain(|p| p.block_type != BLOCK_PADDING);
                if length > 0 {
                    planned.push(Planned { block_type: BLOCK_PADDING, length, source: Source::Zeros });
                }
            }
            Padding::Use => {
                let now = total(&planned);
                if now > room {
                    take_from_padding(&mut planned, now - room);
                } else if now < room {
                    give_to_padding(&mut planned, room - now);
                }
            }
        }
        let fits = total(&planned) == room;
        Ok((planned, fits))
    }

    /// Checks that `file` still has the marker and every block header where they were read.
    fn check_unchanged<R: Read + Seek>(&self, file: &mut R) -> Result<()> {
        file.seek(SeekFrom::Start(self.marker_offset))?;
        if read_array::<4, _>(file).map_err(|e| eof_is(e, CHANGED))? != STREAM_MARKER {
            return Err(CHANGED);
        }
        let mut position = self.marker_offset + STREAM_MARKER.len() as u64;
        for &(offset, header) in &self.original {
            if offset != position {
                file.seek(SeekFrom::Start(offset))?;
            }
            if read_array::<4, _>(file).map_err(|e| eof_is(e, CHANGED))? != header {
                return Err(CHANGED);
            }
            position = offset + HEADER_LENGTH;
        }
        Ok(())
    }
}

/// A block as it will be written.
struct Planned<'a> {
    block_type: u8,
    length: u32,
    source: Source<'a>,
}

enum Source<'a> {
    /// A body in memory, and where it is in the file if it is what was read from there.
    Bytes(&'a [u8], Option<u64>),
    /// A body still in the file, at this offset.
    InFile(u64),
    /// Padding.
    Zeros,
}

impl Planned<'_> {
    fn header(&self, is_last: bool) -> [u8; 4] {
        let length = self.length.to_be_bytes();
        [self.block_type | if is_last { 0x80 } else { 0 }, length[1], length[2], length[3]]
    }
}

/// Frees `need` bytes by cutting down or removing padding blocks, the last first. Does
/// nothing unless exactly `need` bytes can be freed.
fn take_from_padding(planned: &mut Vec<Planned<'_>>, mut need: u64) {
    // What becomes of each padding block: `None` is removal.
    let mut changes: Vec<(usize, Option<u32>)> = Vec::new();
    for (index, block) in planned.iter().enumerate().rev() {
        if need == 0 {
            break;
        }
        if block.block_type != BLOCK_PADDING {
            continue;
        }
        let length = u64::from(block.length);
        if need >= length + HEADER_LENGTH {
            changes.push((index, None));
            need -= length + HEADER_LENGTH;
        } else {
            // The whole body if that leaves one to three bytes to find in an earlier block.
            let cut = need.min(length);
            changes.push((index, Some((length - cut) as u32)));
            need -= cut;
        }
    }
    if need != 0 {
        return;
    }
    // The indices are in descending order, so removing one does not disturb the rest.
    for (index, change) in changes {
        match change {
            Some(length) => planned[index].length = length,
            None => {
                planned.remove(index);
            }
        }
    }
}

/// Fills `spare` bytes by growing the last padding block or, with none, adding one at the
/// end. Does nothing if that cannot be done exactly.
fn give_to_padding(planned: &mut Vec<Planned<'_>>, spare: u64) {
    if let Some(block) = planned.iter_mut().rev().find(|p| p.block_type == BLOCK_PADDING) {
        let length = u64::from(block.length) + spare;
        if length <= MAX_BLOCK_LENGTH as u64 {
            block.length = length as u32;
        }
    } else if spare >= HEADER_LENGTH && spare - HEADER_LENGTH <= MAX_BLOCK_LENGTH as u64 {
        let length = (spare - HEADER_LENGTH) as u32;
        planned.push(Planned { block_type: BLOCK_PADDING, length, source: Source::Zeros });
    }
}

/// True if `meta`, written with this padding rule, takes exactly the room the metadata had
/// when it was read, so that [`write_in_place`] can write it. False as well if it cannot be
/// written at all. Needs no access to the file.
pub fn fits_in_place(meta: &Metadata, padding: Padding) -> bool {
    meta.plan(padding).is_ok_and(|(_, fits)| fits)
}

/// Writes the edited metadata into `file`, the file `meta` was read from, without moving the
/// audio. Only bytes of the metadata region that have to change are written: blocks that stay
/// where they are, and padding that stays padding, are not touched (so bytes of an old padding
/// block that were not zero stay as they were).
///
/// Fails, before writing, if the metadata does not fit ([`fits_in_place`]), cannot be written
/// at all, or the file is not as it was when read. Everything that has to be read is read
/// before the first write. See the [module documentation](self) for what a failure during the
/// writing leaves.
pub fn write_in_place<F: Read + Write + Seek>(
    file: &mut F,
    meta: &Metadata,
    padding: Padding,
) -> std::result::Result<(), InPlaceError> {
    let untouched = |error| InPlaceError { error, file_modified: false };
    let writes = plan_in_place(file, meta, padding).map_err(untouched)?;
    if writes.is_empty() {
        return Ok(());
    }
    let run = |file: &mut F| -> io::Result<()> {
        for write in &writes {
            file.seek(SeekFrom::Start(write.offset))?;
            match &write.data {
                Data::Header(bytes) => file.write_all(bytes)?,
                Data::Borrowed(bytes) => file.write_all(bytes)?,
                Data::Owned(bytes) => file.write_all(bytes)?,
                Data::Zeros(length) => write_zeros(file, *length)?,
            }
        }
        file.flush()
    };
    run(file).map_err(|e| InPlaceError { error: Error::Io(e), file_modified: true })
}

/// One piece of an in-place write.
struct Piece<'a> {
    offset: u64,
    data: Data<'a>,
}

enum Data<'a> {
    Header([u8; 4]),
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
    Zeros(u64),
}

/// Everything [`write_in_place`] does short of writing: the list of writes, in the order they
/// are to be made.
fn plan_in_place<'a, F: Read + Seek>(file: &mut F, meta: &'a Metadata, padding: Padding) -> Result<Vec<Piece<'a>>> {
    let (planned, fits) = meta.plan(padding)?;
    if !fits {
        return Err(NO_FIT);
    }
    meta.check_unchanged(file)?;

    // The bodies of the old padding blocks: what is there needs no writing to become padding.
    let old_padding: Vec<(u64, u64)> = meta
        .original
        .iter()
        .filter(|(_, header)| header[0] & 0x7f == BLOCK_PADDING)
        .map(|&(offset, header)| (offset + HEADER_LENGTH, offset + HEADER_LENGTH + u64::from(header_length(&header))))
        .collect();
    let old_header_at = |offset: u64| {
        meta.original.binary_search_by_key(&offset, |&(o, _)| o).ok().map(|i| meta.original[i].1)
    };

    let mut headers: Vec<Piece> = Vec::new();
    let mut bodies: Vec<Piece> = Vec::new();
    let mut position = meta.marker_offset + STREAM_MARKER.len() as u64;
    for (index, block) in planned.iter().enumerate() {
        let header = block.header(index + 1 == planned.len());
        if old_header_at(position) != Some(header) {
            headers.push(Piece { offset: position, data: Data::Header(header) });
        }
        let body_offset = position + HEADER_LENGTH;
        let end = body_offset + u64::from(block.length);
        match block.source {
            Source::Bytes(_, Some(origin)) | Source::InFile(origin) if origin == body_offset => {}
            Source::Bytes(bytes, _) => bodies.push(Piece { offset: body_offset, data: Data::Borrowed(bytes) }),
            Source::InFile(origin) => {
                // The block moves: it has to be in memory before anything is written over it.
                file.seek(SeekFrom::Start(origin))?;
                let body = read_body(file, block.length).map_err(|e| eof_is(e, CHANGED))?;
                bodies.push(Piece { offset: body_offset, data: Data::Owned(body) });
            }
            Source::Zeros => {
                let mut at = body_offset;
                for &(from, to) in &old_padding {
                    if to <= at || from >= end {
                        continue;
                    }
                    if from > at {
                        bodies.push(Piece { offset: at, data: Data::Zeros(from - at) });
                    }
                    at = to.min(end);
                }
                if at < end {
                    bodies.push(Piece { offset: at, data: Data::Zeros(end - at) });
                }
            }
        }
        position = end;
    }

    // The order (see the module documentation). `headers` is in file order, so its first
    // entry is where the old and the new chain of blocks part. Before it is written, the new
    // headers behind it that do not touch an old header go in: they land in the bodies of old
    // blocks, where no reader looks for a header yet. Those that do overlap an old header
    // would break the old chain, so they wait until the switch has been made.
    let mut writes = Vec::with_capacity(headers.len() + bodies.len());
    if !headers.is_empty() {
        let switch = headers.remove(0);
        let overlaps_old = |offset: u64| {
            let from = meta.original.partition_point(|&(o, _)| o + HEADER_LENGTH <= offset);
            meta.original.get(from).is_some_and(|&(o, _)| o < offset + HEADER_LENGTH)
        };
        let (late, early): (Vec<_>, Vec<_>) = headers.into_iter().partition(|w| overlaps_old(w.offset));
        writes.extend(early);
        writes.push(switch);
        writes.extend(late);
    }
    writes.extend(bodies);
    Ok(writes)
}

/// Writes a copy of the file `source`, which `meta` was read from, to `out` with the edited
/// metadata: everything up to and including the `fLaC` marker, the blocks, then everything
/// from the first frame to the end of the file. The audio and the bodies of blocks that are
/// still in the file are passed through in pieces of 64 KiB; the file is never held in
/// memory.
///
/// Whether the blocks can be written, and whether `source` is still as it was when read, is
/// checked before the first byte goes to `out`. `out` is flushed at the end.
pub fn write_copy<R: Read + Seek, W: Write>(
    source: &mut R,
    meta: &Metadata,
    padding: Padding,
    out: &mut W,
) -> Result<()> {
    let (planned, _) = meta.plan(padding)?;
    meta.check_unchanged(source)?;

    let mut buffer = vec![0u8; CHUNK];
    source.seek(SeekFrom::Start(0))?;
    copy_exactly(source, out, meta.marker_offset + STREAM_MARKER.len() as u64, &mut buffer)?;
    for (index, block) in planned.iter().enumerate() {
        out.write_all(&block.header(index + 1 == planned.len()))?;
        match block.source {
            Source::Bytes(bytes, _) => out.write_all(bytes)?,
            Source::Zeros => write_zeros(out, u64::from(block.length))?,
            Source::InFile(offset) => {
                source.seek(SeekFrom::Start(offset))?;
                copy_exactly(source, out, u64::from(block.length), &mut buffer)?;
            }
        }
    }
    source.seek(SeekFrom::Start(meta.audio_offset))?;
    loop {
        let n = read_some(source, &mut buffer)?;
        if n == 0 {
            break;
        }
        out.write_all(&buffer[..n])?;
    }
    out.flush()?;
    Ok(())
}

/// Finds the `fLaC` marker: at the start, or after any ID3v2 tags, as the decoder accepts.
fn find_marker<R: Read + Seek>(file: &mut R) -> Result<u64> {
    let mut position = 0u64;
    loop {
        file.seek(SeekFrom::Start(position))?;
        let mut start = [0u8; 10];
        let mut have = 0;
        while have < start.len() {
            let n = read_some(file, &mut start[have..])?;
            if n == 0 {
                break;
            }
            have += n;
        }
        let start = &start[..have];
        if start.starts_with(&STREAM_MARKER) {
            return Ok(position);
        }
        let is_header = start.starts_with(b"ID3");
        let is_footer = start.starts_with(b"3DI");
        if start.len() < 10 || !(is_header || is_footer) {
            return Err(Error::NotFlac);
        }
        // "ID3", two version bytes that are never 0xFF, flags, and the length of what follows
        // as four bytes of seven bits. A version 2.4 footer repeats the header behind the tag.
        if start[3] == 0xff || start[4] == 0xff || start[6..10].iter().any(|&b| b >= 0x80) {
            return Err(Error::Metadata("the ID3v2 tag in front of the stream is malformed"));
        }
        let length = start[6..10].iter().fold(0u64, |n, &b| n << 7 | u64::from(b));
        position += 10 + if is_header { length } else { 0 };
    }
}

/// Parses the body of a comment block exactly: the vendor string and the comments, with no
/// byte left over and no count that the block does not bear out.
fn parse_comments(body: &[u8]) -> Result<(&[u8], Vec<&[u8]>)> {
    fn take<'a>(rest: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
        if rest.len() < n {
            return Err(BAD_COMMENTS);
        }
        let (head, tail) = rest.split_at(n);
        *rest = tail;
        Ok(head)
    }
    fn length(rest: &mut &[u8]) -> Result<usize> {
        let b = take(rest, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }
    let mut rest = body;
    let vendor_length = length(&mut rest)?;
    let vendor = take(&mut rest, vendor_length)?;
    let count = length(&mut rest)?;
    // Each comment takes at least its four length bytes.
    if count > rest.len() / 4 {
        return Err(BAD_COMMENTS);
    }
    // Room is made as the comments turn up, not on the word of the count.
    let mut comments = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let n = length(&mut rest)?;
        comments.push(take(&mut rest, n)?);
    }
    if !rest.is_empty() {
        return Err(BAD_COMMENTS);
    }
    Ok((vendor, comments))
}

fn header_length(header: &[u8; 4]) -> u32 {
    u32::from(header[1]) << 16 | u32::from(header[2]) << 8 | u32::from(header[3])
}

/// An end of file where bytes were expected becomes `error`.
fn eof_is(e: io::Error, error: Error) -> Error {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        error
    } else {
        Error::Io(e)
    }
}

/// `read` that tries again when interrupted.
fn read_some<R: Read>(reader: &mut R, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

fn read_array<const N: usize, R: Read>(reader: &mut R) -> io::Result<[u8; N]> {
    let mut bytes = [0u8; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Reads a block body of `length` bytes. The memory grows as the bytes arrive, so a length
/// the file does not bear out allocates nothing to speak of.
fn read_body<R: Read>(reader: &mut R, length: u32) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    reader.by_ref().take(u64::from(length)).read_to_end(&mut body)?;
    if body.len() as u64 != u64::from(length) {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(body)
}

/// Copies exactly `length` bytes. A source that ends early is an error.
fn copy_exactly<R: Read, W: Write>(source: &mut R, out: &mut W, mut length: u64, buffer: &mut [u8]) -> Result<()> {
    while length > 0 {
        let want = length.min(buffer.len() as u64) as usize;
        let n = read_some(source, &mut buffer[..want])?;
        if n == 0 {
            return Err(CHANGED);
        }
        out.write_all(&buffer[..n])?;
        length -= n as u64;
    }
    Ok(())
}

fn write_zeros<W: Write>(out: &mut W, mut length: u64) -> io::Result<()> {
    const ZEROS: [u8; 4096] = [0; 4096];
    while length > 0 {
        let n = length.min(ZEROS.len() as u64) as usize;
        out.write_all(&ZEROS[..n])?;
        length -= n as u64;
    }
    Ok(())
}
