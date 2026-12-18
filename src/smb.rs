//! Files on SMB shares, read with libsmb2 (Android, which can't mount shares).
//!
//! A path on a share is written `smb://server/share/folder/file.flac`. The login for a share
//! comes from the settings (`smb_login`); without one, barfoo connects as a guest. Each open
//! file and each folder listing has its own connection: libsmb2 contexts aren't shared between
//! threads, and adding files reads many at once.

use anyhow::{anyhow, bail, Result};
use std::ffi::{c_char, c_int, c_void, CStr, CString};

#[repr(C)]
struct Context {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Default)]
struct Stat {
    kind: u32,
    nlink: u32,
    ino: u64,
    size: u64,
    times: [u64; 8],
}

#[repr(C)]
struct DirEntry {
    name: *const c_char,
    st: Stat,
}

const TYPE_DIRECTORY: u32 = 1;
const SIGNING_ENABLED: u16 = 1;

#[link(name = "smb2", kind = "static")]
extern "C" {
    fn smb2_init_context() -> *mut Context;
    fn smb2_destroy_context(smb2: *mut Context);
    fn smb2_set_user(smb2: *mut Context, user: *const c_char);
    fn smb2_set_password(smb2: *mut Context, password: *const c_char);
    fn smb2_set_security_mode(smb2: *mut Context, mode: u16);
    fn smb2_set_timeout(smb2: *mut Context, seconds: c_int);
    fn smb2_connect_share(smb2: *mut Context, server: *const c_char, share: *const c_char, user: *const c_char) -> c_int;
    fn smb2_get_error(smb2: *mut Context) -> *const c_char;
    fn smb2_open(smb2: *mut Context, path: *const c_char, flags: c_int) -> *mut c_void;
    fn smb2_close(smb2: *mut Context, fh: *mut c_void) -> c_int;
    fn smb2_pread(smb2: *mut Context, fh: *mut c_void, buf: *mut u8, count: u32, offset: u64) -> c_int;
    fn smb2_fstat(smb2: *mut Context, fh: *mut c_void, st: *mut Stat) -> c_int;
    fn smb2_stat(smb2: *mut Context, path: *const c_char, st: *mut Stat) -> c_int;
    fn smb2_opendir(smb2: *mut Context, path: *const c_char) -> *mut c_void;
    fn smb2_readdir(smb2: *mut Context, dir: *mut c_void) -> *const DirEntry;
    fn smb2_closedir(smb2: *mut Context, dir: *mut c_void);
}

pub const PREFIX: &str = "smb://";

pub fn is_smb(path: &str) -> bool {
    path.len() > PREFIX.len() && path[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
}

/// `smb://server/share/a/b` → ("server", "share", "a/b").
fn split(path: &str) -> Result<(&str, &str, &str)> {
    if !is_smb(path) {
        bail!("{path} is not on an SMB share");
    }
    let rest = &path[PREFIX.len()..];
    let (server, rest) = rest.split_once('/').unwrap_or((rest, ""));
    let (share, inner) = rest.split_once('/').unwrap_or((rest, ""));
    if server.is_empty() || share.is_empty() {
        bail!("{path}: an SMB path is smb://server/share/...");
    }
    if inner.split('/').any(|c| c == "..") {
        bail!("{path}: no .. in share paths");
    }
    Ok((server, share, inner.trim_matches('/')))
}

/// A connection to one share.
struct Conn(*mut Context);
unsafe impl Send for Conn {}

impl Drop for Conn {
    fn drop(&mut self) {
        // Destroying the context closes the socket, which ends the session on the server too.
        // No smb2_disconnect_share: after a failed call it can leave a request queued whose
        // callback points into a finished stack frame, which the destroy then calls.
        unsafe { smb2_destroy_context(self.0) };
    }
}

impl Conn {
    fn open(server: &str, share: &str) -> Result<Self> {
        let login = crate::config::smb_login(server, share);
        let ctx = unsafe { smb2_init_context() };
        if ctx.is_null() {
            bail!("out of memory");
        }
        let conn = Conn(ctx);
        let c = |s: &str| CString::new(s).map_err(|_| anyhow!("NUL in SMB login"));
        let (user, password) = match &login {
            Some((u, p)) => (c(u)?, c(p)?),
            None => (c("guest")?, c("")?),
        };
        let (cs, csh) = (c(server)?, c(share)?);
        unsafe {
            smb2_set_security_mode(ctx, SIGNING_ENABLED);
            smb2_set_timeout(ctx, 15);
            smb2_set_user(ctx, user.as_ptr());
            smb2_set_password(ctx, password.as_ptr());
            if smb2_connect_share(ctx, cs.as_ptr(), csh.as_ptr(), user.as_ptr()) < 0 {
                bail!("can't connect to //{server}/{share}: {}", conn.error());
            }
        }
        Ok(conn)
    }

    fn error(&self) -> String {
        let p = unsafe { smb2_get_error(self.0) };
        if p.is_null() { "unknown error".into() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
    }
}

/// An open file on a share.
pub struct File {
    conn: Conn,
    fh: *mut c_void,
    pub size: u64,
    pub pos: u64,
    /// A call failed: the connection is not used again, not even to close the file.
    broken: bool,
    /// Read ahead of small reads (libbluray asks for 6 KiB at a time), and where it starts.
    ahead: Vec<u8>,
    ahead_at: u64,
}
unsafe impl Send for File {}

/// How much a small read fetches: each read is a round trip to the server.
const AHEAD: usize = 1 << 20;

impl File {
    pub fn open(path: &str) -> Result<Self> {
        let (server, share, inner) = split(path)?;
        let conn = Conn::open(server, share)?;
        let p = CString::new(inner)?;
        let fh = unsafe { smb2_open(conn.0, p.as_ptr(), libc::O_RDONLY) };
        if fh.is_null() {
            bail!("open {path}: {}", conn.error());
        }
        let mut st = Stat::default();
        let size = if unsafe { smb2_fstat(conn.0, fh, &mut st) } == 0 { st.size } else { 0 };
        Ok(File { conn, fh, size, pos: 0, broken: false, ahead: Vec::new(), ahead_at: 0 })
    }

    /// Read at the current position; 0 at the end.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        // Reading at or past the end is an error over SMB, not a short read.
        let left = self.size.saturating_sub(self.pos);
        if left == 0 || buf.is_empty() {
            return Ok(0);
        }
        if buf.len() >= AHEAD {
            let n = self.pread(buf, self.pos)?;
            self.pos += n as u64;
            return Ok(n);
        }
        let held = self.pos >= self.ahead_at && self.pos < self.ahead_at + self.ahead.len() as u64;
        if !held {
            let mut ahead = std::mem::take(&mut self.ahead);
            ahead.resize((AHEAD as u64).min(left) as usize, 0);
            let r = self.pread(&mut ahead, self.pos);
            let n = *r.as_ref().unwrap_or(&0);
            ahead.truncate(n);
            self.ahead = ahead;
            self.ahead_at = self.pos;
            r?;
            if n == 0 {
                return Ok(0);
            }
        }
        let from = (self.pos - self.ahead_at) as usize;
        let n = buf.len().min(self.ahead.len() - from);
        buf[..n].copy_from_slice(&self.ahead[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }

    /// One read from the server at `at`, up to 1 MiB (libsmb2 splits it into the server's
    /// maximum itself); 0 at the end.
    fn pread(&mut self, buf: &mut [u8], at: u64) -> Result<usize> {
        if self.broken {
            bail!("read: the connection failed earlier");
        }
        let n = (buf.len() as u64).min(self.size.saturating_sub(at)).min(1 << 20) as u32;
        if n == 0 {
            return Ok(0);
        }
        let r = unsafe { smb2_pread(self.conn.0, self.fh, buf.as_mut_ptr(), n, at) };
        if r < 0 {
            self.broken = true;
            bail!("read: {}", self.conn.error());
        }
        Ok(r as usize)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        if !self.broken {
            unsafe { smb2_close(self.conn.0, self.fh) };
        }
    }
}

impl std::io::Read for File {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        File::read(self, buf).map_err(std::io::Error::other)
    }
}

impl std::io::Seek for File {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        let p = match to {
            std::io::SeekFrom::Start(p) => p as i64,
            std::io::SeekFrom::End(d) => self.size as i64 + d,
            std::io::SeekFrom::Current(d) => self.pos as i64 + d,
        };
        if p < 0 {
            return Err(std::io::Error::other("seek before the start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

/// A folder's entries: (name, is a folder). Hidden entries are left out.
pub fn list(path: &str) -> Result<Vec<(String, bool)>> {
    let (server, share, inner) = split(path)?;
    let conn = Conn::open(server, share)?;
    let p = CString::new(inner)?;
    let dir = unsafe { smb2_opendir(conn.0, p.as_ptr()) };
    if dir.is_null() {
        bail!("list {path}: {}", conn.error());
    }
    let mut out = Vec::new();
    loop {
        let e = unsafe { smb2_readdir(conn.0, dir) };
        if e.is_null() {
            break;
        }
        let e = unsafe { &*e };
        let name = unsafe { CStr::from_ptr(e.name) }.to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        out.push((name, e.st.kind == TYPE_DIRECTORY));
    }
    unsafe { smb2_closedir(conn.0, dir) };
    Ok(out)
}

pub fn is_dir(path: &str) -> bool {
    stat(path).is_some_and(|(dir, _)| dir)
}

/// Whether a path is a folder, and its size; None when it isn't there (or can't be reached).
pub fn stat(path: &str) -> Option<(bool, u64)> {
    let (server, share, inner) = split(path).ok()?;
    let conn = Conn::open(server, share).ok()?;
    if inner.is_empty() {
        return Some((true, 0));
    }
    let p = CString::new(inner).ok()?;
    let mut st = Stat::default();
    (unsafe { smb2_stat(conn.0, p.as_ptr(), &mut st) } == 0).then_some((st.kind == TYPE_DIRECTORY, st.size))
}
