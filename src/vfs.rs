//! Paths barfoo reads itself rather than through the operating system: SMB and NFS shares on
//! Android (`smb://server/share/...`, `nfs://server/export/...`). Elsewhere shares are mounted
//! and every path is an ordinary one.

use anyhow::Result;
use std::io::{Read, Seek, SeekFrom};

/// A path that starts with `scheme` (`smb://`, `nfs://`; any case) and has more after it.
/// Compares bytes: a path from the API can start with any characters, and slicing the text at
/// the scheme's length would panic inside a multi-byte one.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn has_scheme(path: &str, scheme: &str) -> bool {
    path.len() > scheme.len() && path.as_bytes()[..scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
}

/// A path on a share that barfoo reads itself.
pub fn is_remote(path: &str) -> bool {
    #[cfg(target_os = "android")]
    {
        crate::smb::is_smb(path) || crate::nfs::is_nfs(path)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = path;
        false
    }
}

/// Whether a share path is a folder, and its size; None when it isn't there (or can't be
/// reached). None for other paths too.
#[cfg(target_os = "android")]
fn remote_stat(path: &str) -> Option<Option<(bool, u64)>> {
    if crate::smb::is_smb(path) {
        Some(crate::smb::stat(path))
    } else if crate::nfs::is_nfs(path) {
        Some(crate::nfs::stat(path))
    } else {
        None
    }
}

pub fn is_dir(path: &str) -> bool {
    #[cfg(target_os = "android")]
    if let Some(st) = remote_stat(path) {
        return st.is_some_and(|(dir, _)| dir);
    }
    std::path::Path::new(path).is_dir()
}

/// A folder, here or on a share: (name, is a folder) for each entry, hidden ones left out.
pub fn list(path: &str) -> Result<Vec<(String, bool)>> {
    #[cfg(target_os = "android")]
    if crate::smb::is_smb(path) {
        return crate::smb::list(path);
    }
    #[cfg(target_os = "android")]
    if crate::nfs::is_nfs(path) {
        return crate::nfs::list(path);
    }
    let mut out = Vec::new();
    for e in std::fs::read_dir(path)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') {
            out.push((name, e.path().is_dir()));
        }
    }
    Ok(out)
}

/// Idle connections to shares, kept for reuse: opening one (and for NFS, mounting) is several
/// round trips, and listing a large folder tree opens one per folder. One idle for more than
/// a minute is not used again, as servers drop idle sessions: it is closed the next time its
/// share is asked for. A pooled connection that fails is retried on a new one; one whose
/// server answered that the file isn't there works, and is kept.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub struct Pool<C> {
    idle: std::sync::Mutex<Option<std::collections::HashMap<String, Vec<(std::time::Instant, C)>>>>,
}

/// Why a call on a share connection failed.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub enum Failure {
    /// The server answered no (no such file, no permission): the connection works, and asking
    /// again on another would get the same answer.
    Refused(anyhow::Error),
    /// Anything else: the connection may be gone.
    Lost(anyhow::Error),
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl Failure {
    /// A failed call by the errno it gave.
    pub fn new(errno: i32, error: anyhow::Error) -> Self {
        match errno {
            libc::ENOENT | libc::ENOTDIR | libc::EISDIR | libc::EACCES => Failure::Refused(error),
            _ => Failure::Lost(error),
        }
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl<C: Send> Pool<C> {
    /// Longest a connection waits idle, and most kept for one share.
    const IDLE: std::time::Duration = std::time::Duration::from_secs(60);
    const MOST: usize = 32;

    pub const fn new() -> Self {
        Pool { idle: std::sync::Mutex::new(None) }
    }

    /// The most recently used idle connection to `key`, if one is fresh enough.
    pub fn take(&self, key: &str) -> Option<C> {
        let mut stale = Vec::new();
        let found = {
            let mut idle = self.idle.lock().unwrap();
            let list = idle.get_or_insert_with(Default::default).entry(key.to_string()).or_default();
            let now = std::time::Instant::now();
            let keep = list.iter().position(|(t, _)| now.duration_since(*t) < Self::IDLE).unwrap_or(list.len());
            stale.extend(list.drain(..keep));
            list.pop().map(|(_, c)| c)
        };
        // Closed outside the lock: closing is a call to the server.
        drop(stale);
        found
    }

    pub fn give(&self, key: &str, conn: C) {
        let spare = {
            let mut idle = self.idle.lock().unwrap();
            let list = idle.get_or_insert_with(Default::default).entry(key.to_string()).or_default();
            list.push((std::time::Instant::now(), conn));
            (list.len() > Self::MOST).then(|| list.remove(0))
        };
        drop(spare);
    }

    pub fn clear(&self) {
        let all = self.idle.lock().unwrap().take();
        drop(all);
    }

    /// Run `f` on a connection to `key`: a pooled one, or (when there is none, or `f` loses
    /// it) a new one from `open`. The connection goes back to the pool unless it was lost.
    pub fn with<T>(&self, key: &str, open: impl Fn() -> Result<C>, f: impl Fn(&C) -> Result<T, Failure>) -> Result<T> {
        self.with_owned(key, open, |c| match f(&c) {
            Ok(v) => {
                self.give(key, c);
                Ok(v)
            }
            Err(e) => Err((c, e)),
        })
    }

    /// `with`, for an `f` that keeps the connection (an open file has its own) unless it fails.
    pub fn with_owned<T>(&self, key: &str, open: impl Fn() -> Result<C>, f: impl Fn(C) -> Result<T, (C, Failure)>) -> Result<T> {
        if let Some(c) = self.take(key) {
            match f(c) {
                Ok(v) => return Ok(v),
                Err((c, Failure::Refused(e))) => {
                    self.give(key, c);
                    return Err(e);
                }
                // The server dropped it while it was idle, most likely.
                Err((_, Failure::Lost(_))) => {}
            }
        }
        f(open()?).map_err(|(c, e)| match e {
            Failure::Refused(e) => {
                self.give(key, c);
                e
            }
            Failure::Lost(e) => e,
        })
    }
}

/// Close idle share connections (the settings changed: logins or exports may have too).
pub fn drop_connections() {
    #[cfg(target_os = "android")]
    {
        crate::smb::POOL.clear();
        crate::nfs::POOL.clear();
    }
}

/// A file on a share, as its protocol reads it: at a position, with no state of its own.
pub trait Source: Send {
    fn size(&self) -> u64;
    /// Up to `buf.len()` bytes at `at`; 0 at the end.
    fn pread(&mut self, buf: &mut [u8], at: u64) -> Result<usize>;
}

/// How much a small read fetches: each read is a round trip to the server.
const AHEAD: usize = 1 << 20;

/// A share's file read like a local one: a position, and reading ahead of small reads
/// (libbluray asks for 6 KiB at a time).
pub struct Remote {
    src: Box<dyn Source>,
    size: u64,
    pos: u64,
    ahead: Vec<u8>,
    ahead_at: u64,
}

impl Remote {
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn new(src: Box<dyn Source>) -> Self {
        Remote { size: src.size(), src, pos: 0, ahead: Vec::new(), ahead_at: 0 }
    }

    fn read_ahead(&mut self, buf: &mut [u8]) -> Result<usize> {
        let left = self.size.saturating_sub(self.pos);
        if left == 0 || buf.is_empty() {
            return Ok(0);
        }
        if buf.len() >= AHEAD {
            let want = (buf.len() as u64).min(left) as usize;
            let n = self.src.pread(&mut buf[..want], self.pos)?;
            self.pos += n as u64;
            return Ok(n);
        }
        let held = self.pos >= self.ahead_at && self.pos < self.ahead_at + self.ahead.len() as u64;
        if !held {
            let mut ahead = std::mem::take(&mut self.ahead);
            ahead.resize((AHEAD as u64).min(left) as usize, 0);
            let r = self.src.pread(&mut ahead, self.pos);
            ahead.truncate(*r.as_ref().unwrap_or(&0));
            self.ahead = ahead;
            self.ahead_at = self.pos;
            if r? == 0 {
                return Ok(0);
            }
        }
        let from = (self.pos - self.ahead_at) as usize;
        let n = buf.len().min(self.ahead.len() - from);
        buf[..n].copy_from_slice(&self.ahead[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Read for Remote {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read_ahead(buf).map_err(std::io::Error::other)
    }
}

impl Seek for Remote {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::End(d) => self.size as i64 + d,
            SeekFrom::Current(d) => self.pos as i64 + d,
        };
        if p < 0 {
            return Err(std::io::Error::other("seek before the start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

/// A file opened for reading, here or on a share: what barfoo's own readers (SACD, DVD-Audio,
/// DSF packaging, the DLNA server, FFmpeg's input from shares) use in place of `std::fs::File`.
pub enum File {
    Local(std::fs::File),
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    Remote(Remote),
}

impl File {
    pub fn open(path: impl AsRef<str>) -> std::io::Result<Self> {
        let path = path.as_ref();
        #[cfg(target_os = "android")]
        {
            let other = std::io::Error::other;
            if crate::smb::is_smb(path) {
                return crate::smb::File::open(path).map(|f| File::Remote(Remote::new(Box::new(f)))).map_err(other);
            }
            if crate::nfs::is_nfs(path) {
                return crate::nfs::File::open(path).map(|f| File::Remote(Remote::new(Box::new(f)))).map_err(other);
            }
        }
        std::fs::File::open(path).map(File::Local)
    }

    pub fn len(&self) -> std::io::Result<u64> {
        match self {
            File::Local(f) => Ok(f.metadata()?.len()),
            File::Remote(r) => Ok(r.size),
        }
    }
}

impl Read for File {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            File::Local(f) => f.read(buf),
            File::Remote(r) => r.read(buf),
        }
    }
}

impl Seek for File {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        match self {
            File::Local(f) => f.seek(to),
            File::Remote(r) => r.seek(to),
        }
    }
}

/// A whole file.
pub fn read(path: &str) -> Result<Vec<u8>> {
    let mut d = Vec::new();
    File::open(path)?.read_to_end(&mut d)?;
    Ok(d)
}

/// A file (not a folder) that is there.
pub fn is_file(path: &str) -> bool {
    #[cfg(target_os = "android")]
    if let Some(st) = remote_stat(path) {
        return st.is_some_and(|(dir, _)| !dir);
    }
    std::path::Path::new(path).is_file()
}

/// A file's size; 0 when it can't be read.
pub fn size(path: &str) -> u64 {
    #[cfg(target_os = "android")]
    if let Some(st) = remote_stat(path) {
        return st.map(|(_, n)| n).unwrap_or(0);
    }
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// A file's size and time of change (none on a share), to tell whether it is still the file
/// read before. None when it can't be read.
pub fn stamp(path: &str) -> Option<(u64, Option<std::time::SystemTime>)> {
    #[cfg(target_os = "android")]
    if let Some(st) = remote_stat(path) {
        return st.map(|(_, n)| (n, None));
    }
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()))
}

/// A whole (small) file: barfoo's XML beside a disc image, say.
pub fn read_to_string(path: &str) -> Result<String> {
    let mut s = String::new();
    File::open(path)?.read_to_string(&mut s)?;
    Ok(s)
}

pub fn exists(path: &str) -> bool {
    #[cfg(target_os = "android")]
    if let Some(st) = remote_stat(path) {
        return st.is_some();
    }
    std::path::Path::new(path).exists()
}

/// `dir/name`: `/` on a share, the system's separator elsewhere.
pub fn join(dir: &str, name: &str) -> String {
    if is_remote(dir) {
        format!("{}/{name}", dir.trim_end_matches('/'))
    } else {
        std::path::Path::new(dir).join(name).to_string_lossy().into_owned()
    }
}

/// Every file under a share folder, in sorted order, as `scan` lists local folders.
pub fn walk(dir: &str, out: &mut Vec<String>) {
    let Ok(mut entries) = list(dir) else { return };
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, is_dir) in entries {
        let p = join(dir, &name);
        if is_dir {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// An FFmpeg input for a share path: FFmpeg reads it through `io_open` and frees it through
/// `io_close2`, so the context closes like any other.
#[cfg(target_os = "android")]
pub fn ffmpeg_input(path: &str) -> Result<ffmpeg_next::format::context::Input> {
    use ffmpeg_next::ffi::*;
    use std::ffi::{c_char, c_int, c_void, CString};

    const BUF: usize = 1 << 16;

    unsafe extern "C" fn read(opaque: *mut c_void, buf: *mut u8, size: c_int) -> c_int {
        let f = unsafe { &mut *(opaque as *mut File) };
        let to = unsafe { std::slice::from_raw_parts_mut(buf, size as usize) };
        match f.read(to) {
            Ok(0) => AVERROR_EOF,
            Ok(n) => n as c_int,
            Err(_) => AVERROR(libc::EIO),
        }
    }

    unsafe extern "C" fn seek(opaque: *mut c_void, offset: i64, whence: c_int) -> i64 {
        let f = unsafe { &mut *(opaque as *mut File) };
        let to = match whence & !AVSEEK_FORCE {
            AVSEEK_SIZE => return f.len().map(|n| n as i64).unwrap_or(AVERROR(libc::EIO) as i64),
            libc::SEEK_SET => SeekFrom::Start(offset.max(0) as u64),
            libc::SEEK_CUR => SeekFrom::Current(offset),
            libc::SEEK_END => SeekFrom::End(offset),
            _ => return AVERROR(libc::EINVAL) as i64,
        };
        f.seek(to).map(|p| p as i64).unwrap_or(AVERROR(libc::EINVAL) as i64)
    }

    unsafe extern "C" fn open(_s: *mut AVFormatContext, pb: *mut *mut AVIOContext, url: *const c_char, flags: c_int, _o: *mut *mut AVDictionary) -> c_int {
        if flags & AVIO_FLAG_WRITE != 0 {
            return AVERROR(libc::EACCES);
        }
        let url = unsafe { std::ffi::CStr::from_ptr(url) }.to_string_lossy();
        // Not ENOENT: an unreachable server would read as a missing file.
        let Ok(file) = File::open(&*url) else { return AVERROR(libc::EIO) };
        unsafe {
            let buf = av_malloc(BUF) as *mut u8;
            if buf.is_null() {
                return AVERROR(libc::ENOMEM);
            }
            let opaque = Box::into_raw(Box::new(file)) as *mut c_void;
            let ctx = avio_alloc_context(buf, BUF as c_int, 0, opaque, Some(read), None, Some(seek));
            if ctx.is_null() {
                av_free(buf as *mut c_void);
                drop(Box::from_raw(opaque as *mut File));
                return AVERROR(libc::ENOMEM);
            }
            *pb = ctx;
        }
        0
    }

    unsafe extern "C" fn close(_s: *mut AVFormatContext, pb: *mut AVIOContext) -> c_int {
        if pb.is_null() {
            return 0;
        }
        unsafe {
            drop(Box::from_raw((*pb).opaque as *mut File));
            av_freep(&mut (*pb).buffer as *mut *mut u8 as *mut c_void);
            let mut pb = pb;
            avio_context_free(&mut pb);
        }
        0
    }

    unsafe {
        let mut ctx = avformat_alloc_context();
        if ctx.is_null() {
            anyhow::bail!("out of memory");
        }
        (*ctx).io_open = Some(open);
        (*ctx).io_close2 = Some(close);
        let url = CString::new(path)?;
        let r = avformat_open_input(&mut ctx, url.as_ptr(), std::ptr::null(), std::ptr::null_mut());
        if r < 0 {
            // avformat_open_input frees the context when it fails.
            anyhow::bail!("open {path}: {}", ffmpeg_next::Error::from(r));
        }
        let r = avformat_find_stream_info(ctx, std::ptr::null_mut());
        if r < 0 {
            avformat_close_input(&mut ctx);
            anyhow::bail!("open {path}: {}", ffmpeg_next::Error::from(r));
        }
        Ok(ffmpeg_next::format::context::Input::wrap(ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::{has_scheme, Failure, Pool};
    use std::cell::Cell;

    #[test]
    fn a_refusal_keeps_the_connection_and_a_loss_opens_another() {
        let pool: Pool<u32> = Pool::new();
        let opened = Cell::new(0);
        let open = || {
            opened.set(opened.get() + 1);
            Ok(opened.get())
        };
        let refuse = |_: &u32| -> Result<(), Failure> { Err(Failure::new(libc::ENOENT, anyhow::anyhow!("no such file"))) };
        assert!(pool.with("s", open, refuse).is_err());
        assert!(pool.with("s", open, refuse).is_err());
        assert_eq!(opened.get(), 1, "a missing file costs no new connection");
        // The pooled connection is lost: the call goes through on a new one, which is kept.
        let lost = |c: &u32| if *c == 1 { Err(Failure::new(libc::EIO, anyhow::anyhow!("reset"))) } else { Ok(*c) };
        assert_eq!(pool.with("s", open, lost).unwrap(), 2);
        assert_eq!(pool.take("s"), Some(2));
        assert_eq!(pool.take("s"), None);
    }

    #[test]
    fn scheme_of_any_path() {
        assert!(has_scheme("smb://nas/music", "smb://"));
        assert!(has_scheme("NFS://nas/export", "nfs://"));
        assert!(!has_scheme("smb://", "smb://"), "the scheme alone is no path");
        assert!(!has_scheme("/music/a.flac", "smb://"));
        // Byte 6, the scheme's length, falls inside a multi-byte character in each of these.
        for path in ["/aaaaé/b.flac", "smb:/é", "a€€€", "/aa🎵/x"] {
            assert!(!path.is_char_boundary(6));
            assert!(!has_scheme(path, "smb://"), "{path}");
            assert!(!has_scheme(path, "nfs://"), "{path}");
        }
    }
}
