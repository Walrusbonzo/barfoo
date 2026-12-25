//! Decoding ahead of the output, on a thread of its own: a slow stretch, or a share that keeps a read
//! waiting, isn't heard as long as what is held lasts.

use crate::decode::{Chunk, PcmFormat, Stream};
use crate::track::Track;
use anyhow::{anyhow, Result};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// How much is held at most, in seconds. The output's own buffer comes on top.
const HELD: f64 = 3.0;
/// Chunks are handed out in pieces of at most this many seconds, so that the engine sees to its commands
/// between them.
const PIECE: f64 = 0.05;

/// A track on its way to being open. Its decoding goes on from there, so it is ready to be heard at once.
pub struct Opening {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    opened: std::sync::mpsc::Receiver<Result<(PcmFormat, String)>>,
}

impl Opening {
    /// Waits until it is open.
    pub fn finish(mut self) -> Result<Ahead> {
        let (fmt, codec) = self.opened.recv().map_err(|_| anyhow!("the decoder crashed"))??;
        Ok(Ahead { shared: self.shared.clone(), thread: self.thread.take(), fmt, codec })
    }
}

impl Drop for Opening {
    /// One that isn't wanted any more ends by itself: opening can take long on a share.
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.shared.lock().quit = true;
            self.shared.changed.notify_all();
        }
    }
}

/// `Stream`, with the decoding done ahead.
pub struct Ahead {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    fmt: PcmFormat,
    codec: String,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// What was decoded, in order; the end or an error comes last.
    ready: VecDeque<Result<Option<Chunk>>>,
    /// Samples in `ready`.
    held: usize,
    /// Nothing more comes, unless there is a seek.
    ended: bool,
    /// Where to go, and what came of it.
    seek: Option<f64>,
    sought: Option<Result<()>>,
    /// The thread is to end.
    quit: bool,
    /// The thread has ended.
    gone: bool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed.wait(state).unwrap_or_else(|e| e.into_inner())
    }
}

/// Says that the thread has ended, also when it panicked: nobody must wait for it then.
struct Leaving(Arc<Shared>);
impl Drop for Leaving {
    fn drop(&mut self) {
        self.0.lock().gone = true;
        self.0.changed.notify_all();
    }
}

impl Ahead {
    /// As `Stream::open`, but without waiting for it.
    pub fn begin(track: &Arc<Track>, sink: &[String]) -> Result<Opening> {
        let (track, sink) = (track.clone(), sink.to_vec());
        Self::start(move || {
            let mut stream = Stream::open(&track, &sink)?;
            stream.spread(crate::spread::threads());
            Ok(stream)
        })
    }

    fn start(open: impl FnOnce() -> Result<Stream> + Send + 'static) -> Result<Opening> {
        let shared = Arc::new(Shared::default());
        let (tx, opened) = std::sync::mpsc::channel();
        let theirs = Leaving(shared.clone());
        let thread = std::thread::Builder::new().name("decoder".into()).spawn(move || {
            let stream = match open() {
                Ok(s) => s,
                Err(e) => return drop(tx.send(Err(e))),
            };
            let _ = tx.send(Ok((stream.fmt().clone(), stream.codec().to_string())));
            decode(stream, &theirs.0);
        })?;
        Ok(Opening { shared, thread: Some(thread), opened })
    }

    /// Whether all of it has been decoded, though not all of that may have been heard.
    pub fn ended(&self) -> bool {
        self.shared.lock().ended
    }

    pub fn fmt(&self) -> &PcmFormat {
        &self.fmt
    }

    pub fn codec(&self) -> &str {
        &self.codec
    }

    /// The next piece of audio, waiting for it if need be.
    pub fn next(&mut self) -> Result<Option<Chunk>> {
        let mut state = self.shared.lock();
        loop {
            if let Some(chunk) = state.ready.pop_front() {
                if let Ok(Some(c)) = &chunk {
                    state.held -= c.data.len();
                    self.shared.changed.notify_all();
                }
                return chunk;
            }
            if state.gone {
                return Err(anyhow!("the decoder crashed"));
            }
            if state.ended {
                return Ok(None);
            }
            state = self.shared.wait(state);
        }
    }

    /// Go to `secs`. What was decoded before is dropped, unless it can't be done.
    pub fn seek(&mut self, secs: f64) -> Result<()> {
        let mut state = self.shared.lock();
        (state.seek, state.sought) = (Some(secs), None);
        self.shared.changed.notify_all();
        loop {
            if let Some(result) = state.sought.take() {
                return result;
            }
            if state.gone {
                return Err(anyhow!("the decoder crashed"));
            }
            state = self.shared.wait(state);
        }
    }
}

impl Drop for Ahead {
    /// Waits for the thread, whose decoder has its say in the log as it is dropped.
    fn drop(&mut self) {
        self.shared.lock().quit = true;
        self.shared.changed.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The thread's work.
fn decode(mut stream: Stream, shared: &Shared) {
    let channels = stream.fmt().channels.max(1) as usize;
    let second = stream.fmt().rate as f64 * channels as f64;
    let most = (HELD * second) as usize;
    let piece = ((PIECE * stream.fmt().rate as f64) as usize).max(1) * channels;
    loop {
        let mut state = shared.lock();
        while !state.quit && state.seek.is_none() && (state.ended || state.held >= most) {
            state = shared.wait(state);
        }
        if state.quit {
            return;
        }
        let seek = state.seek.take();
        drop(state);
        if let Some(secs) = seek {
            let result = stream.seek(secs);
            let mut state = shared.lock();
            if result.is_ok() {
                state.ready.clear();
                state.held = 0;
                state.ended = false;
            }
            state.sought = Some(result);
            shared.changed.notify_all();
            continue;
        }
        let chunk = stream.next();
        let mut state = shared.lock();
        match chunk {
            Ok(Some(c)) => {
                state.held += c.data.len();
                if c.data.len() <= piece {
                    state.ready.push_back(Ok(Some(c)));
                } else {
                    for (i, data) in c.data.chunks(piece).enumerate() {
                        let pos = c.pos + (i * piece) as f64 / second;
                        state.ready.push_back(Ok(Some(Chunk { data: data.to_vec(), pos })));
                    }
                }
            }
            last => {
                state.ended = true;
                state.ready.push_back(last);
            }
        }
        shared.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::Decoder;

    /// A FLAC file of noise, removed when dropped, and its samples.
    struct Noise(std::path::PathBuf, Vec<i32>);
    impl Drop for Noise {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    const RATE: usize = 8000;
    fn noise(name: &str, seconds: usize) -> Noise {
        let path = std::env::temp_dir().join(format!("barfoo-ahead-{name}-{}.flac", std::process::id()));
        let mut state = 1u32;
        let samples: Vec<i32> = (0..seconds * RATE * 2)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                state as i32 >> 16 << 16
            })
            .collect();
        let config = crate::flac::encoder::Config::new(RATE as u32, 2, 16);
        let mut e = crate::flac::encoder::Encoder::new_seekable(std::fs::File::create(&path).unwrap(), config).unwrap();
        e.write_interleaved_left_justified(&samples).unwrap();
        e.finish().unwrap();
        Noise(path, samples)
    }

    fn open(n: &Noise) -> Ahead {
        let path = n.0.to_str().unwrap().to_string();
        Ahead::start(move || Ok(Stream::Pcm(Decoder::open(&path, 0)?))).unwrap().finish().unwrap()
    }

    fn rest(a: &mut Ahead) -> Vec<i32> {
        let mut all = Vec::new();
        while let Some(c) = a.next().unwrap() {
            all.extend(c.data);
        }
        all
    }

    /// Waits until the thread has done all it does unasked.
    fn settled(a: &Ahead) -> usize {
        loop {
            let state = a.shared.lock();
            if state.ended || state.held >= (HELD * RATE as f64 * 2.0) as usize {
                return state.held;
            }
            drop(a.shared.wait(state));
        }
    }

    #[test]
    fn all_of_it_comes_in_order() {
        let n = noise("order", 10);
        let mut a = open(&n);
        let (mut all, mut at) = (Vec::new(), 0.0);
        while let Some(c) = a.next().unwrap() {
            assert!((c.pos - at).abs() < 1e-6, "{} is not {at}", c.pos);
            assert!(c.data.len() <= (PIECE * RATE as f64) as usize * 2);
            at += c.data.len() as f64 / 2.0 / RATE as f64;
            all.extend(c.data);
        }
        assert!(all == n.1);
        assert!(a.next().unwrap().is_none());
    }

    #[test]
    fn no_more_is_held_than_wanted() {
        let n = noise("held", 20);
        let mut a = open(&n);
        let most = (HELD * RATE as f64 * 2.0) as usize;
        // A FLAC block may go over it.
        assert!((most..most + 2 * 65536).contains(&settled(&a)));
        assert!(rest(&mut a) == n.1);
    }

    #[test]
    fn seeks_drop_what_was_held() {
        let n = noise("seek", 10);
        let mut a = open(&n);
        // Before anything is read, in the middle, at the end of the decoding but not of the playing,
        // and after the end.
        for (secs, read) in [(4.0, 3), (1.0, 0), (8.0, 1), (9.5, usize::MAX), (2.0, usize::MAX)] {
            a.seek(secs).unwrap();
            settled(&a);
            let first = a.next().unwrap().unwrap();
            assert!((first.pos - secs).abs() < 1e-6);
            let from = (secs * RATE as f64) as usize * 2;
            let mut got = first.data;
            for _ in 0..read {
                let Some(c) = a.next().unwrap() else { break };
                got.extend(c.data);
            }
            assert!(n.1[from..].starts_with(&got));
            assert!(read < usize::MAX || got.len() == n.1.len() - from);
        }
    }

    #[test]
    fn it_ends_when_dropped_or_crashed() {
        let n = noise("drop", 20);
        drop(open(&n));
        let a = open(&n);
        settled(&a);
        drop(a);
        assert!(Ahead::start(|| Err(anyhow!("no such file"))).unwrap().finish().is_err());
        assert!(Ahead::start(|| panic!("meant to happen")).unwrap().finish().is_err());
    }

    #[test]
    fn one_that_is_not_wanted_ends_by_itself() {
        let n = noise("unwanted", 20);
        let path = n.0.to_str().unwrap().to_string();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let opening = Ahead::start(move || {
            let _ = wait.recv();
            Ok(Stream::Pcm(Decoder::open(&path, 0)?))
        })
        .unwrap();
        let shared = opening.shared.clone();
        // It doesn't wait for the opening, which hasn't even begun.
        drop(opening);
        drop(go);
        let mut state = shared.lock();
        while !state.gone {
            state = shared.wait(state);
        }
    }
}
