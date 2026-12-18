//! Paths barfoo reads itself rather than through the operating system: SMB shares on Android
//! (`smb://server/share/...`). Elsewhere shares are mounted and every path is an ordinary one.

use anyhow::Result;

/// A path on a share that barfoo reads itself.
pub fn is_remote(path: &str) -> bool {
    #[cfg(target_os = "android")]
    {
        crate::smb::is_smb(path)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = path;
        false
    }
}

pub fn is_dir(path: &str) -> bool {
    #[cfg(target_os = "android")]
    if crate::smb::is_smb(path) {
        return crate::smb::is_dir(path);
    }
    std::path::Path::new(path).is_dir()
}

/// A folder on a share: (name, is a folder) for each entry, hidden ones left out.
pub fn list(path: &str) -> Result<Vec<(String, bool)>> {
    #[cfg(target_os = "android")]
    if crate::smb::is_smb(path) {
        return crate::smb::list(path);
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
        let f = unsafe { &mut *(opaque as *mut crate::smb::File) };
        let to = unsafe { std::slice::from_raw_parts_mut(buf, size as usize) };
        match f.read(to) {
            Ok(0) => AVERROR_EOF,
            Ok(n) => n as c_int,
            Err(_) => AVERROR(libc::EIO),
        }
    }

    unsafe extern "C" fn seek(opaque: *mut c_void, offset: i64, whence: c_int) -> i64 {
        let f = unsafe { &mut *(opaque as *mut crate::smb::File) };
        let to = match whence & !AVSEEK_FORCE {
            AVSEEK_SIZE => return f.size as i64,
            libc::SEEK_SET => offset,
            libc::SEEK_CUR => f.pos as i64 + offset,
            libc::SEEK_END => f.size as i64 + offset,
            _ => return AVERROR(libc::EINVAL) as i64,
        };
        if to < 0 {
            return AVERROR(libc::EINVAL) as i64;
        }
        f.pos = to as u64;
        to
    }

    unsafe extern "C" fn open(_s: *mut AVFormatContext, pb: *mut *mut AVIOContext, url: *const c_char, flags: c_int, _o: *mut *mut AVDictionary) -> c_int {
        if flags & AVIO_FLAG_WRITE != 0 {
            return AVERROR(libc::EACCES);
        }
        let url = unsafe { std::ffi::CStr::from_ptr(url) }.to_string_lossy();
        // Not ENOENT: an unreachable server would read as a missing file.
        let Ok(file) = crate::smb::File::open(&url) else { return AVERROR(libc::EIO) };
        unsafe {
            let buf = av_malloc(BUF) as *mut u8;
            if buf.is_null() {
                return AVERROR(libc::ENOMEM);
            }
            let opaque = Box::into_raw(Box::new(file)) as *mut c_void;
            let ctx = avio_alloc_context(buf, BUF as c_int, 0, opaque, Some(read), None, Some(seek));
            if ctx.is_null() {
                av_free(buf as *mut c_void);
                drop(Box::from_raw(opaque as *mut crate::smb::File));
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
            drop(Box::from_raw((*pb).opaque as *mut crate::smb::File));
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
