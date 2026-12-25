//! A fast FLAC decoder and encoder, ported from libFLAC.
//!
//! Decoding: [`decoder::Decoder`] reads a native FLAC stream from any `Read` (and seeks when the
//! reader is also `Seek`), and gives the audio as blocks of interleaved `i32` samples.
//!
//! Encoding: [`encoder::Encoder`] takes interleaved `i32` samples and writes a FLAC stream with
//! the same compression decisions as libFLAC at levels 0 to 8.
//!
//! Modules here refer to each other with `super::`, never `crate::`.

#[cfg(target_arch = "aarch64")]
mod cores;
mod crc;
mod error;
pub mod format;
mod md5;
#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
pub(crate) mod neon;

// Decoder side.
mod bitreader;
#[cfg(target_arch = "arm")]
#[path = "rice32.rs"]
pub(crate) mod rice;
#[cfg(target_arch = "aarch64")]
#[path = "rice64.rs"]
pub(crate) mod rice;
pub mod decoder;
mod metadata_read;

// Encoder side.
mod bitwriter;
pub mod encoder;
mod fixed;
mod lpc;
mod metadata_write;
mod window;

pub mod metadata_edit;

pub use error::{Error, Result};
pub use format::{MetadataBlock, Picture, SeekPoint, StreamInfo, VorbisComment};
/// The MD5 hasher the decoder and the encoder use for the audio, for a caller that checks
/// audio of its own against a stream's.
pub use md5::{update_all, Md5, ABREAST};
#[cfg(target_arch = "x86_64")]
pub(crate) use md5::groups as md5_groups;
#[cfg(target_arch = "aarch64")]
pub(crate) use cores::{in_order, in_order_lately};
#[cfg(target_arch = "aarch64")]
pub(crate) use cores::{straight, woven, woven_two};
pub(crate) use md5::Deferred;
