// The buffer here replaces the read callback and word buffer of libFLAC's bit reader
// (src/libFLAC/bitreader.c); the code is new, the role is the same.
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The decoder's input buffer.
//!
//! Frames are decoded straight from this buffer, so it always holds a whole frame before
//! decoding starts. It keeps track of the stream offset of its contents, which is what seeking
//! and error reports need.

use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

/// The buffer never shrinks below this.
const MIN_CAPACITY: usize = 128 * 1024;

pub(super) struct Input<R> {
    reader: R,
    buf: Vec<u8>,
    /// Index in `buf` of the next unconsumed byte.
    pos: usize,
    /// End of the valid bytes in `buf`.
    end: usize,
    /// Stream offset of `buf[0]`.
    base: u64,
    /// The reader has reported the end of the stream.
    eof: bool,
}

impl<R: Read> Input<R> {
    pub fn new(reader: R) -> Input<R> {
        Input { reader, buf: Vec::new(), pos: 0, end: 0, base: 0, eof: false }
    }

    pub fn into_inner(self) -> R {
        self.reader
    }

    /// The unconsumed bytes that are buffered.
    #[inline]
    pub fn data(&self) -> &[u8] {
        &self.buf[self.pos..self.end]
    }

    #[inline]
    pub fn available(&self) -> usize {
        self.end - self.pos
    }

    /// Stream offset of the next unconsumed byte.
    #[inline]
    pub fn position(&self) -> u64 {
        self.base + self.pos as u64
    }

    /// True once the reader has reported the end of the stream. Buffered bytes may remain.
    #[inline]
    pub fn at_eof(&self) -> bool {
        self.eof
    }

    #[inline]
    pub fn consume(&mut self, n: usize) {
        self.pos = self.pos.saturating_add(n).min(self.end);
    }

    /// Moves back to a stream offset that is still in the buffer (nothing has been read since
    /// the bytes there were consumed). Returns false, changing nothing, if it is not.
    pub fn rewind_to(&mut self, offset: u64) -> bool {
        match offset.checked_sub(self.base) {
            Some(delta) if delta <= self.pos as u64 => {
                self.pos = delta as usize;
                true
            }
            _ => false,
        }
    }

    /// Reads until at least `want` unconsumed bytes are buffered or the stream ends.
    pub fn fill(&mut self, want: usize) -> io::Result<()> {
        if self.available() >= want || self.eof {
            return Ok(());
        }
        if self.pos > 0 {
            self.buf.copy_within(self.pos..self.end, 0);
            self.base += self.pos as u64;
            self.end -= self.pos;
            self.pos = 0;
        }
        let capacity = MIN_CAPACITY.max(want.saturating_mul(2));
        if self.buf.len() < capacity {
            self.buf.resize(capacity, 0);
        }
        while self.end < want {
            let space = &mut self.buf[self.end..];
            let room = space.len();
            match self.reader.read(space) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                // A reader must not claim more than it was given; do not trust it to.
                Ok(n) => self.end += n.min(room),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Reads the next `n` bytes of the stream into a new vector, which comes back shorter if
    /// the stream ends first. Memory is taken as the bytes arrive, not up front, so a length
    /// field that lies cannot make this allocate more than the stream holds.
    pub fn read_vec(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let buffered = n.min(self.available());
        let mut out = Vec::with_capacity(buffered);
        out.extend_from_slice(&self.data()[..buffered]);
        self.consume(buffered);
        let rest = n - buffered;
        if rest > 0 && !self.eof {
            // The buffer is empty now, so the reader can deliver straight into the vector.
            self.base += self.end as u64;
            self.pos = 0;
            self.end = 0;
            let got = (&mut self.reader).take(rest as u64).read_to_end(&mut out)?;
            self.base += got as u64;
            if got < rest {
                self.eof = true;
            }
        }
        Ok(out)
    }

    /// Skips the next `n` bytes of the stream. Returns false if the stream ends first.
    pub fn skip(&mut self, n: u64) -> io::Result<bool> {
        let mut left = n;
        loop {
            let step = left.min(self.available() as u64) as usize;
            self.consume(step);
            left -= step as u64;
            if left == 0 {
                return Ok(true);
            }
            if self.eof {
                return Ok(false);
            }
            self.fill(1)?;
        }
    }

    /// Puts bytes back in front of the unconsumed data, as if they had not been read.
    pub fn unread(&mut self, bytes: &[u8]) {
        let rest = self.available();
        let mut buf = vec![0u8; MIN_CAPACITY.max(bytes.len() + rest)];
        buf[..bytes.len()].copy_from_slice(bytes);
        buf[bytes.len()..bytes.len() + rest].copy_from_slice(&self.buf[self.pos..self.end]);
        self.base = self.position().saturating_sub(bytes.len() as u64);
        self.buf = buf;
        self.pos = 0;
        self.end = bytes.len() + rest;
    }
}

impl<R: Read + Seek> Input<R> {
    /// Length of the stream in bytes. The reader is left where the buffer expects it.
    pub fn stream_length(&mut self) -> io::Result<u64> {
        let length = self.reader.seek(SeekFrom::End(0))?;
        self.reader.seek(SeekFrom::Start(self.base + self.end as u64))?;
        Ok(length)
    }

    /// Continues reading at a stream offset.
    pub fn seek_to(&mut self, offset: u64) -> io::Result<()> {
        // A target inside the buffer needs no I/O.
        if offset >= self.base && offset - self.base <= self.end as u64 {
            self.pos = (offset - self.base) as usize;
            return Ok(());
        }
        self.reader.seek(SeekFrom::Start(offset))?;
        self.base = offset;
        self.pos = 0;
        self.end = 0;
        self.eof = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A reader that hands out a few bytes at a time.
    struct Trickle<'a>(&'a [u8], usize);

    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.1.min(buf.len()).min(self.0.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 31 + i / 251) as u8).collect()
    }

    #[test]
    fn fill_consume_and_offsets() {
        let bytes = pattern(500_000);
        let mut input = Input::new(Trickle(&bytes, 7001));
        let mut at = 0usize;
        let mut step = 1usize;
        loop {
            input.fill(step).unwrap();
            assert_eq!(input.position(), at as u64);
            let take = step.min(input.available());
            assert_eq!(&input.data()[..take], &bytes[at..at + take]);
            input.consume(take);
            at += take;
            if take < step {
                assert!(input.at_eof());
                break;
            }
            step = step * 3 % 200_003 + 1;
        }
        assert_eq!(at, bytes.len());
    }

    #[test]
    fn read_vec_skip_and_unread() {
        let bytes = pattern(400_000);
        let mut input = Input::new(Trickle(&bytes, 5000));
        input.fill(10).unwrap();
        assert_eq!(input.read_vec(3).unwrap(), &bytes[..3]);
        assert_eq!(input.read_vec(300_000).unwrap(), &bytes[3..300_003]);
        assert_eq!(input.position(), 300_003);
        assert!(input.skip(1000).unwrap());
        assert_eq!(input.position(), 301_003);
        let block = input.read_vec(50).unwrap();
        input.unread(&block);
        assert_eq!(input.position(), 301_003);
        input.fill(60).unwrap();
        assert_eq!(&input.data()[..60], &bytes[301_003..301_063]);
        assert_eq!(input.read_vec(1_000_000).unwrap(), &bytes[301_003..]);
        assert!(input.at_eof());
        assert!(!input.skip(1).unwrap());
    }

    #[test]
    fn rewind_and_seek() {
        let bytes = pattern(300_000);
        let mut input = Input::new(Cursor::new(&bytes));
        assert_eq!(input.stream_length().unwrap(), 300_000);
        input.fill(100).unwrap();
        input.consume(90);
        assert!(input.rewind_to(40));
        assert_eq!(input.position(), 40);
        assert!(!input.rewind_to(41));
        input.seek_to(250_000).unwrap();
        input.fill(10).unwrap();
        assert_eq!(&input.data()[..10], &bytes[250_000..250_010]);
        assert_eq!(input.stream_length().unwrap(), 300_000);
        input.fill(50_000).unwrap();
        assert_eq!(input.available(), 50_000);
        assert_eq!(input.data(), &bytes[250_000..]);
        input.seek_to(250_100).unwrap();
        assert_eq!(input.data(), &bytes[250_100..]);
        input.seek_to(5).unwrap();
        input.fill(3).unwrap();
        assert_eq!(&input.data()[..3], &bytes[5..8]);
    }
}
