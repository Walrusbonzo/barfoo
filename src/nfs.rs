//! Files on NFS shares, read with libnfs (Android, which can't mount shares).
//!
//! A path on a share is written `nfs://server/export/folder/file.flac`. Where the export ends
//! and the folder begins isn't in the path, so the exports are listed in the settings
//! (`nfs_export = //server/export`) and the longest that matches is the one. NFS 4.2 is tried
//! first, then 4.1, 4.0 and 3 (what Linux mounts by default, newest first); what an export
//! answers to is remembered. barfoo identifies itself as the
//! app's own user (AUTH_SYS), so the files must be readable by anyone, and the server must
//! accept connections from unprivileged ports (`insecure` in Linux's exports).
//!
//! Each open file and each folder listing has its own connection, as for SMB: libnfs contexts
//! aren't shared between threads, and adding files reads many at once.

use crate::vfs::Failure;
use anyhow::{anyhow, bail, Result};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::Mutex;

#[repr(C)]
struct Context {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Default)]
struct Stat {
    dev: u64,
    ino: u64,
    mode: u64,
    nlink: u64,
    uid: u64,
    gid: u64,
    rdev: u64,
    size: u64,
    rest: [u64; 9],
}

/// The start of libnfs's `struct nfsdirent`: as far as barfoo reads.
#[repr(C)]
struct DirEntry {
    next: *mut DirEntry,
    name: *const c_char,
    inode: u64,
    kind: u32,
    mode: u32,
}

const NF3DIR: u32 = 2;
const S_IFMT: u64 = 0o170000;
const S_IFDIR: u64 = 0o040000;

#[link(name = "nfs", kind = "static")]
extern "C" {
    fn nfs_init_context() -> *mut Context;
    fn nfs_destroy_context(nfs: *mut Context);
    fn nfs_get_error(nfs: *mut Context) -> *const c_char;
    fn nfs_set_version(nfs: *mut Context, version: c_int) -> c_int;
    fn nfs_set_timeout(nfs: *mut Context, milliseconds: c_int);
    fn nfs_mount(nfs: *mut Context, server: *const c_char, export: *const c_char) -> c_int;
    fn nfs_open(nfs: *mut Context, path: *const c_char, flags: c_int, fh: *mut *mut c_void) -> c_int;
    fn nfs_close(nfs: *mut Context, fh: *mut c_void) -> c_int;
    fn nfs_pread(nfs: *mut Context, fh: *mut c_void, buf: *mut c_void, count: usize, offset: u64) -> c_int;
    fn nfs_fstat64(nfs: *mut Context, fh: *mut c_void, st: *mut Stat) -> c_int;
    fn nfs_stat64(nfs: *mut Context, path: *const c_char, st: *mut Stat) -> c_int;
    fn nfs_opendir(nfs: *mut Context, path: *const c_char, dir: *mut *mut c_void) -> c_int;
    fn nfs_readdir(nfs: *mut Context, dir: *mut c_void) -> *const DirEntry;
    fn nfs_closedir(nfs: *mut Context, dir: *mut c_void);
}

pub const PREFIX: &str = "nfs://";

pub fn is_nfs(path: &str) -> bool {
    crate::vfs::has_scheme(path, PREFIX)
}

/// `nfs://server/export/a/b` → ("server", "/export", "/a/b"), by the exports in the settings.
fn split(path: &str) -> Result<(String, String, String)> {
    if !is_nfs(path) {
        bail!("{path} is not on an NFS share");
    }
    let rest = &path[PREFIX.len()..];
    let (server, inner) = rest.split_once('/').map(|(s, i)| (s, format!("/{i}"))).unwrap_or((rest, "/".into()));
    if server.is_empty() {
        bail!("{path}: an NFS path is nfs://server/export/...");
    }
    if inner.split('/').any(|c| c == "..") {
        bail!("{path}: no .. in share paths");
    }
    let inner = inner.trim_end_matches('/');
    let export = crate::config::nfs_exports(server)
        .into_iter()
        .map(|e| e.trim_end_matches('/').to_string())
        .filter(|e| inner == e || inner.strip_prefix(e.as_str()).is_some_and(|r| r.starts_with('/')))
        .max_by_key(|e| e.len())
        .ok_or_else(|| anyhow!("{path}: no NFS export of {server} is set for it"))?;
    let within = &inner[export.len()..];
    Ok((server.to_string(), export.clone(), if within.is_empty() { "/".into() } else { within.to_string() }))
}

/// libnfs's version numbers (NFS_V4_2, NFS_V4_1, NFS_V4, NFS_V3), newest first.
const VERSIONS_TRIED: [c_int; 4] = [42, 41, 4, 3];

fn version_name(v: c_int) -> String {
    if v > 9 { format!("{}.{}", v / 10, v % 10) } else { v.to_string() }
}

/// The NFS version each export answered to.
static VERSIONS: Mutex<Option<HashMap<String, c_int>>> = Mutex::new(None);

/// Idle connections, by `//server/export`.
pub static POOL: crate::vfs::Pool<Conn> = crate::vfs::Pool::new();

/// A connection to one export.
pub struct Conn(*mut Context);
unsafe impl Send for Conn {}

impl Drop for Conn {
    fn drop(&mut self) {
        unsafe { nfs_destroy_context(self.0) };
    }
}

impl Conn {
    fn open(server: &str, export: &str) -> Result<Self> {
        let key = format!("//{server}{export}");
        Self::reachable(server).map_err(|e| anyhow!("can't mount {server}:{export}: {e}"))?;
        let known = VERSIONS.lock().unwrap().get_or_insert_with(HashMap::new).get(&key).copied();
        let mut errors = Vec::new();
        // The one that worked last time first: the server may have stopped offering it.
        for version in known.into_iter().chain(VERSIONS_TRIED.into_iter().filter(|v| Some(*v) != known)) {
            match Self::mount(server, export, version) {
                Ok(conn) => {
                    VERSIONS.lock().unwrap().get_or_insert_with(HashMap::new).insert(key, version);
                    return Ok(conn);
                }
                Err(e) => errors.push(e),
            }
        }
        bail!("can't mount {server}:{export}: {}", errors.join("; "))
    }

    /// libnfs's timeout covers requests, not connecting: a server whose packets are dropped
    /// (no network, or Android blocking an app in the background) would leave the mount waiting
    /// for ever. So first see that the NFS port answers at all.
    fn reachable(server: &str) -> Result<(), String> {
        use std::net::{TcpStream, ToSocketAddrs};
        let addrs: Vec<_> = (server, 2049).to_socket_addrs().map_err(|e| format!("{server}: {e}"))?.collect();
        let mut last = format!("{server}: no address");
        for a in addrs {
            match TcpStream::connect_timeout(&a, std::time::Duration::from_secs(5)) {
                Ok(_) => return Ok(()),
                Err(e) => last = format!("{server} doesn't answer on the NFS port (2049): {e}"),
            }
        }
        Err(last)
    }

    fn mount(server: &str, export: &str, version: c_int) -> Result<Self, String> {
        let ctx = unsafe { nfs_init_context() };
        if ctx.is_null() {
            return Err("out of memory".into());
        }
        let conn = Conn(ctx);
        let (s, e) = (CString::new(server).map_err(|_| "NUL in server")?, CString::new(export).map_err(|_| "NUL in export")?);
        unsafe {
            nfs_set_timeout(ctx, 15_000);
            if nfs_set_version(ctx, version) != 0 {
                return Err(format!("NFS v{} not supported", version_name(version)));
            }
            if nfs_mount(ctx, s.as_ptr(), e.as_ptr()) != 0 {
                return Err(format!("NFS v{}: {}", version_name(version), conn.error()));
            }
        }
        Ok(conn)
    }

    fn error(&self) -> String {
        let p = unsafe { nfs_get_error(self.0) };
        if p.is_null() { "unknown error".into() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
    }
}

/// An open file on a share. Positions and read-ahead are `vfs::Remote`'s. Its connection
/// goes back to the pool when it is closed.
pub struct File {
    conn: Option<Conn>,
    key: String,
    fh: *mut c_void,
    size: u64,
    broken: bool,
}
unsafe impl Send for File {}

impl File {
    pub fn open(path: &str) -> Result<Self> {
        let (server, export, inner) = split(path)?;
        let key = format!("//{server}{export}");
        let p = CString::new(inner)?;
        POOL.with_owned(&key, || Conn::open(&server, &export), |conn| {
            let mut fh = std::ptr::null_mut();
            let r = unsafe { nfs_open(conn.0, p.as_ptr(), libc::O_RDONLY, &mut fh) };
            if r != 0 || fh.is_null() {
                let e = Failure::new(-r, anyhow!("open {path}: {}", conn.error()));
                return Err((conn, e));
            }
            let mut st = Stat::default();
            let r = unsafe { nfs_fstat64(conn.0, fh, &mut st) };
            if r != 0 {
                let e = Failure::new(-r, anyhow!("open {path}: {}", conn.error()));
                unsafe { nfs_close(conn.0, fh) };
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

    /// One read, up to 1 MiB (libnfs cuts it to the server's maximum, so fewer bytes may come).
    fn pread(&mut self, buf: &mut [u8], at: u64) -> Result<usize> {
        if self.broken {
            bail!("read: the connection failed earlier");
        }
        let n = (buf.len() as u64).min(self.size.saturating_sub(at)).min(1 << 20) as usize;
        if n == 0 {
            return Ok(0);
        }
        let r = unsafe { nfs_pread(self.conn(), self.fh, buf.as_mut_ptr().cast(), n, at) };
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
        if !self.broken && unsafe { nfs_close(conn.0, self.fh) } == 0 {
            POOL.give(&self.key, conn);
        }
    }
}

/// A folder's entries: (name, is a folder). Hidden entries are left out.
pub fn list(path: &str) -> Result<Vec<(String, bool)>> {
    let (server, export, inner) = split(path)?;
    let p = CString::new(inner)?;
    POOL.with(&format!("//{server}{export}"), || Conn::open(&server, &export), |conn| list_on(conn, &p, path))
}

fn list_on(conn: &Conn, p: &CStr, path: &str) -> Result<Vec<(String, bool)>, Failure> {
    let mut dir = std::ptr::null_mut();
    let r = unsafe { nfs_opendir(conn.0, p.as_ptr(), &mut dir) };
    if r != 0 || dir.is_null() {
        return Err(Failure::new(-r, anyhow!("list {path}: {}", conn.error())));
    }
    let mut out = Vec::new();
    loop {
        let e = unsafe { nfs_readdir(conn.0, dir) };
        if e.is_null() {
            break;
        }
        let e = unsafe { &*e };
        let name = unsafe { CStr::from_ptr(e.name) }.to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        out.push((name, e.kind == NF3DIR || e.mode as u64 & S_IFMT == S_IFDIR));
    }
    unsafe { nfs_closedir(conn.0, dir) };
    Ok(out)
}

/// Whether a path is a folder, and its size; None when it isn't there (or can't be reached).
pub fn stat(path: &str) -> Option<(bool, u64)> {
    let (server, export, inner) = split(path).ok()?;
    let p = CString::new(inner).ok()?;
    POOL.with(&format!("//{server}{export}"), || Conn::open(&server, &export), |conn| {
        let mut st = Stat::default();
        let r = unsafe { nfs_stat64(conn.0, p.as_ptr(), &mut st) };
        if r != 0 {
            return Err(Failure::new(-r, anyhow!("{}", conn.error())));
        }
        Ok((st.mode & S_IFMT == S_IFDIR, st.size))
    })
    .ok()
}
