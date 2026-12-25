//! Files on SMB shares, read with libsmb2 (Android, which can't mount shares).
//!
//! A path on a share is written `smb://server/share/folder/file.flac`. The login for a share
//! comes from the settings (`smb_login`); without one, barfoo connects as a guest. Each open
//! file and each folder listing has its own connection: libsmb2 contexts aren't shared between
//! threads, and adding files reads many at once.

use crate::vfs::Failure;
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
    fn smb2_set_error(smb2: *mut Context, format: *const c_char, ...);
    fn smb2_get_nterror(smb2: *mut Context) -> c_int;
    fn nterror_to_errno(status: u32) -> c_int;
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
    crate::vfs::has_scheme(path, PREFIX)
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

/// Idle connections, by `server/share`.
pub static POOL: crate::vfs::Pool<Conn> = crate::vfs::Pool::new();

/// A connection to one share.
pub struct Conn(*mut Context);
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

    /// Before a call whose failure `failure` explains: libsmb2 keeps the server's last status
    /// until the next one, so an old "not found" would stand in for a lost connection.
    fn clear_error(&self) {
        unsafe { smb2_set_error(self.0, c"".as_ptr()) };
    }

    /// Why a call that gives no error number of its own (open, opendir) failed. The server's
    /// status is 0 when it didn't answer.
    fn failure(&self, error: anyhow::Error) -> Failure {
        Failure::new(unsafe { nterror_to_errno(smb2_get_nterror(self.0) as u32) }, error)
    }
}

/// An open file on a share. Positions and read-ahead are `vfs::Remote`'s. Its connection
/// goes back to the pool when it is closed.
pub struct File {
    conn: Option<Conn>,
    key: String,
    fh: *mut c_void,
    size: u64,
    /// A call failed: the connection is not used again, not even to close the file.
    broken: bool,
}
unsafe impl Send for File {}

impl File {
    pub fn open(path: &str) -> Result<Self> {
        let (server, share, inner) = split(path)?;
        let key = format!("{server}/{share}");
        let p = CString::new(inner)?;
        POOL.with_owned(&key, || Conn::open(server, share), |conn| {
            conn.clear_error();
            let fh = unsafe { smb2_open(conn.0, p.as_ptr(), libc::O_RDONLY) };
            if fh.is_null() {
                let e = conn.failure(anyhow!("open {path}: {}", conn.error()));
                return Err((conn, e));
            }
            let mut st = Stat::default();
            if unsafe { smb2_fstat(conn.0, fh, &mut st) } != 0 {
                let e = conn.failure(anyhow!("open {path}: {}", conn.error()));
                unsafe { smb2_close(conn.0, fh) };
                return Err((conn, e));
            }
            Ok(File { conn: Some(conn), key: key.clone(), fh, size: st.size, broken: false })
        })
    }

    fn conn(&self) -> *mut Context {
        self.conn.as_ref().map(|c| c.0).unwrap_or(std::ptr::null_mut())
    }
}

impl crate::vfs::Source for File {
    fn size(&self) -> u64 {
        self.size
    }

    /// One read from the server, up to 1 MiB (libsmb2 cuts it to the server's maximum, so
    /// fewer bytes may come). Reading past the end is an error over SMB, so `vfs::Remote` never asks to.
    fn pread(&mut self, buf: &mut [u8], at: u64) -> Result<usize> {
        if self.broken {
            bail!("read: the connection failed earlier");
        }
        let n = (buf.len() as u64).min(self.size.saturating_sub(at)).min(1 << 20) as u32;
        if n == 0 {
            return Ok(0);
        }
        let r = unsafe { smb2_pread(self.conn(), self.fh, buf.as_mut_ptr(), n, at) };
        if r < 0 {
            self.broken = true;
            bail!("read: {}", self.conn.as_ref().map(Conn::error).unwrap_or_default());
        }
        Ok(r as usize)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else { return };
        if !self.broken && unsafe { smb2_close(conn.0, self.fh) } >= 0 {
            POOL.give(&self.key, conn);
        }
    }
}

/// A folder's entries: (name, is a folder). Hidden entries are left out.
pub fn list(path: &str) -> Result<Vec<(String, bool)>> {
    let (server, share, inner) = split(path)?;
    let p = CString::new(inner)?;
    POOL.with(&format!("{server}/{share}"), || Conn::open(server, share), |conn| list_on(conn, &p, path))
}

fn list_on(conn: &Conn, p: &CStr, path: &str) -> Result<Vec<(String, bool)>, Failure> {
    conn.clear_error();
    let dir = unsafe { smb2_opendir(conn.0, p.as_ptr()) };
    if dir.is_null() {
        return Err(conn.failure(anyhow!("list {path}: {}", conn.error())));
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

/// Whether a path is a folder, and its size; None when it isn't there (or can't be reached).
pub fn stat(path: &str) -> Option<(bool, u64)> {
    let (server, share, inner) = split(path).ok()?;
    let p = CString::new(inner).ok()?;
    POOL.with(&format!("{server}/{share}"), || Conn::open(server, share), |conn| {
        if inner.is_empty() {
            return Ok((true, 0));
        }
        let mut st = Stat::default();
        let r = unsafe { smb2_stat(conn.0, p.as_ptr(), &mut st) };
        if r != 0 {
            return Err(Failure::new(-r, anyhow!("{}", conn.error())));
        }
        Ok((st.kind == TYPE_DIRECTORY, st.size))
    })
    .ok()
}
