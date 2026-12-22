//! The error type shared by the decoder and the encoder.

use std::fmt;
use std::io;

/// What can go wrong while reading or writing a FLAC stream.
#[derive(Debug)]
pub enum Error {
    /// The underlying reader or writer failed.
    Io(io::Error),
    /// The input does not start with a FLAC stream (no `fLaC` marker after any ID3v2 tag).
    NotFlac,
    /// A metadata block is malformed beyond use.
    Metadata(&'static str),
    /// The audio cannot be decoded: no further frame could be found, or the stream asks for
    /// something the format does not allow.
    Decode(&'static str),
    /// The encoder was given settings or samples that FLAC cannot represent.
    Encode(&'static str),
    /// A seek could not be carried out.
    Seek(&'static str),
}

/// `Result` with this crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::NotFlac => f.write_str("not a FLAC stream"),
            Error::Metadata(m) => write!(f, "bad FLAC metadata: {m}"),
            Error::Decode(m) => write!(f, "FLAC decoding failed: {m}"),
            Error::Encode(m) => write!(f, "FLAC encoding failed: {m}"),
            Error::Seek(m) => write!(f, "FLAC seek failed: {m}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
