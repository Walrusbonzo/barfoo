//! Blu-ray discs (ISO images, or a folder holding BDMV/), read with libbluray: which playlists
//! hold the music, their chapters (the songs) and audio streams. The audio itself is demuxed
//! by FFmpeg through its `bluray:` protocol, which uses libbluray too. An ISO on an SMB or NFS
//! share (Android) is read block by block through `bd_open_stream`, and FFmpeg reads its
//! playlist from barfoo (`BdStream`) instead.
//!
//! A barfoo track is one chapter of one audio stream of one playlist; its subtrack number is
//! `playlist·4000 + stream·100 + chapter` (stream counted from 0 in the playlist's audio
//! list, chapter from 1).

use anyhow::{anyhow, bail, Result};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::sync::Mutex;

#[repr(C)]
struct StreamInfo {
    coding_type: u8,
    format: u8,
    rate: u8,
    char_code: u8,
    lang: [u8; 4],
    pid: u16,
    aspect: u8,
    subpath_id: u8,
    dynamic_range_type: u8,
    color_space: u8,
    cr_flag: u8,
    hdr_plus_flag: u8,
}

#[repr(C)]
struct ClipInfo {
    pkt_count: u32,
    still_mode: u8,
    still_time: u16,
    video_stream_count: u8,
    audio_stream_count: u8,
    pg_stream_count: u8,
    ig_stream_count: u8,
    sec_audio_stream_count: u8,
    sec_video_stream_count: u8,
    dv_stream_count: u8,
    video_streams: *const StreamInfo,
    audio_streams: *const StreamInfo,
    pg_streams: *const StreamInfo,
    ig_streams: *const StreamInfo,
    sec_audio_streams: *const StreamInfo,
    sec_video_streams: *const StreamInfo,
    dv_streams: *const StreamInfo,
    start_time: u64,
    in_time: u64,
    out_time: u64,
    clip_id: [c_char; 6],
}

#[repr(C)]
struct ChapterInfo {
    idx: u32,
    start: u64,
    duration: u64,
    offset: u64,
    clip_ref: u32,
    chapter_name: *const c_char,
}

#[repr(C)]
struct TitleInfo {
    idx: u32,
    playlist: u32,
    duration: u64,
    clip_count: u32,
    angle_count: u8,
    chapter_count: u32,
    mark_count: u32,
    clips: *const ClipInfo,
    chapters: *const ChapterInfo,
    marks: *const c_void,
    mvc_base_view_r_flag: u8,
    sdr_conversion_notification_flag: u8,
}

#[repr(C)]
struct MetaDl {
    language_code: [c_char; 4],
    filename: *const c_char,
    di_name: *const c_char,
    di_alternative: *const c_char,
    di_num_sets: u8,
    di_set_number: u8,
    toc_count: u32,
    toc_entries: *const c_void,
    thumb_count: u8,
    thumbnails: *const c_void,
}

#[repr(C)]
struct DiscInfo {
    bluray_detected: u8,
    disc_name: *const c_char,
    udf_volume_id: *const c_char,
    disc_id: [u8; 20],
    no_menu_support: u8,
    first_play_supported: u8,
    top_menu_supported: u8,
    num_titles: u32,
    titles: *const c_void,
    first_play: *const c_void,
    top_menu: *const c_void,
    num_hdmv_titles: u32,
    num_bdj_titles: u32,
    num_unsupported_titles: u32,
    bdj_detected: u8,
    bdj_supported: u8,
    libjvm_detected: u8,
    bdj_handled: u8,
    bdj_org_id: [c_char; 9],
    bdj_disc_id: [c_char; 33],
    video_format: u8,
    frame_rate: u8,
    content_exist_3d: u8,
    initial_output_mode_preference: u8,
    provider_data: [u8; 32],
    aacs_detected: u8,
    libaacs_detected: u8,
    aacs_handled: u8,
    aacs_error_code: c_int,
    aacs_mkbv: c_int,
    bdplus_detected: u8,
    libbdplus_detected: u8,
    bdplus_handled: u8,
}

#[repr(C)]
struct Bluray {
    _private: [u8; 0],
}

#[link(name = "bluray")]
extern "C" {
    fn bd_open(device_path: *const c_char, keyfile_path: *const c_char) -> *mut Bluray;
    fn bd_close(bd: *mut Bluray);
    fn bd_get_titles(bd: *mut Bluray, flags: u8, min_title_length: u32) -> u32;
    fn bd_get_title_info(bd: *mut Bluray, title_idx: u32, angle: u32) -> *mut TitleInfo;
    fn bd_get_playlist_info(bd: *mut Bluray, playlist: u32, angle: u32) -> *mut TitleInfo;
    fn bd_free_title_info(info: *mut TitleInfo);
    fn bd_select_playlist(bd: *mut Bluray, playlist: u32) -> c_int;
    fn bd_seek_time(bd: *mut Bluray, tick: u64) -> i64;
    fn bd_tell_time(bd: *mut Bluray) -> u64;
    fn bd_get_disc_info(bd: *mut Bluray) -> *const DiscInfo;
    fn bd_get_meta(bd: *mut Bluray) -> *const MetaDl;
    fn bd_set_debug_mask(mask: u32);
    fn bd_read_file(bd: *mut Bluray, path: *const c_char, data: *mut *mut c_void, size: *mut i64) -> c_int;
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn bd_init() -> *mut Bluray;
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn bd_open_stream(bd: *mut Bluray, handle: *mut c_void, read_blocks: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, c_int) -> c_int) -> c_int;
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn bd_read(bd: *mut Bluray, buf: *mut u8, len: c_int) -> c_int;
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn bd_seek(bd: *mut Bluray, pos: u64) -> i64;
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn bd_tell(bd: *mut Bluray) -> u64;
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn bd_get_title_size(bd: *mut Bluray) -> u64;
}

/// An open disc; closed when dropped. An image on a share is read through the second field,
/// which libbluray holds a pointer to: it is dropped after the disc is closed.
struct Handle(*mut Bluray, #[allow(dead_code)] Option<Box<dyn std::any::Any + Send>>);
unsafe impl Send for Handle {}

/// libbluray's reader for an image on a share: `n` 2048-byte blocks from block `lba`.
/// Returns the whole blocks read.
#[cfg(target_os = "android")]
unsafe extern "C" fn read_blocks(handle: *mut c_void, buf: *mut c_void, lba: c_int, n: c_int) -> c_int {
    use std::io::{Read, Seek, SeekFrom};
    let f = unsafe { &mut *(handle as *mut crate::vfs::File) };
    let want = n.max(0) as usize * 2048;
    let out = unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, want) };
    if f.seek(SeekFrom::Start(lba.max(0) as u64 * 2048)).is_err() {
        return 0;
    }
    let mut got = 0;
    while got < want {
        match f.read(&mut out[got..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => got += k,
        }
    }
    (got / 2048) as c_int
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { bd_close(self.0) }
    }
}

impl Handle {
    fn open(path: &str) -> Result<Self> {
        // libbluray reports on stderr what it can't read (menus, missing timestamps); barfoo
        // doesn't need any of it.
        static QUIET: std::sync::Once = std::sync::Once::new();
        QUIET.call_once(|| unsafe { bd_set_debug_mask(0) });
        if crate::vfs::is_remote(path) {
            return Self::open_remote(path);
        }
        let root = CString::new(root(path))?;
        let bd = unsafe { bd_open(root.as_ptr(), std::ptr::null()) };
        if bd.is_null() {
            bail!("{path} is not a Blu-ray disc");
        }
        Ok(Handle(bd, None))
    }

    /// An ISO image on a share, read block by block. Blu-ray folders on shares aren't read.
    fn open_remote(path: &str) -> Result<Self> {
        if is_folder_disc(path) {
            bail!("{path}: Blu-ray folders on a share can't be read yet (ISO images can)");
        }
        #[cfg(target_os = "android")]
        {
            let mut file = Box::new(crate::vfs::File::open(path)?);
            let image: *mut crate::vfs::File = &mut *file;
            let bd = unsafe { bd_init() };
            if bd.is_null() {
                bail!("out of memory");
            }
            // From here on the handle owns both, and closes the disc before the file goes.
            let handle = Handle(bd, Some(file));
            if unsafe { bd_open_stream(bd, image.cast(), read_blocks) } == 0 {
                bail!("{path} is not a Blu-ray disc");
            }
            Ok(handle)
        }
        #[cfg(not(target_os = "android"))]
        bail!("{path} is on a share barfoo can't read here")
    }

    fn title(&self, info: *mut TitleInfo) -> Option<Title> {
        if info.is_null() {
            return None;
        }
        let t = unsafe { &*info };
        let secs = |ticks: u64| ticks as f64 / 90000.0;
        let clips: Vec<Clip> = (0..t.clip_count as usize)
            .map(|i| unsafe { &*t.clips.add(i) })
            .map(|c| Clip {
                start: secs(c.start_time),
                in_time: secs(c.in_time),
                id: unsafe { CStr::from_ptr(c.clip_id.as_ptr()) }.to_string_lossy().chars().take(5).collect(),
            })
            .collect();
        let audio = (t.clip_count > 0)
            .then(|| unsafe { &*t.clips })
            .map(|c| {
                (0..c.audio_stream_count as usize)
                    .map(|i| unsafe { &*c.audio_streams.add(i) })
                    .map(|s| Audio {
                        pid: s.pid,
                        coding: s.coding_type,
                        lang: String::from_utf8_lossy(&s.lang).trim_end_matches('\0').to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let chapters = (0..t.chapter_count as usize)
            .map(|i| unsafe { &*t.chapters.add(i) })
            .map(|c| (secs(c.start), secs(c.duration)))
            .collect();
        let title = Title { playlist: t.playlist, duration: secs(t.duration), clips, chapters, audio };
        unsafe { bd_free_title_info(info) };
        Some(title)
    }

    fn name(&self) -> String {
        let meta = unsafe { bd_get_meta(self.0) };
        if meta.is_null() {
            return String::new();
        }
        let p = unsafe { (*meta).di_name };
        if p.is_null() {
            return String::new();
        }
        unsafe { CStr::from_ptr(p) }.to_string_lossy().trim().to_string()
    }

    fn read_file(&self, name: &str) -> Option<Vec<u8>> {
        let name = CString::new(name).ok()?;
        let (mut data, mut size) = (std::ptr::null_mut(), 0i64);
        if unsafe { bd_read_file(self.0, name.as_ptr(), &mut data, &mut size) } == 0 || data.is_null() {
            return None;
        }
        let out = unsafe { std::slice::from_raw_parts(data as *const u8, size as usize) }.to_vec();
        unsafe { libc::free(data) };
        Some(out)
    }
}

#[derive(Clone, Debug)]
pub struct Clip {
    /// Where the clip starts on the playlist's timeline, and the timestamp it starts at.
    pub start: f64,
    pub in_time: f64,
    pub id: String,
}

#[derive(Clone, Debug)]
pub struct Audio {
    pub pid: u16,
    /// libbluray's coding type: 0x80 LPCM, 0x81 AC-3, 0x82 DTS, 0x83 TrueHD, 0x84 E-AC-3,
    /// 0x85 DTS-HD HRA, 0x86 DTS-HD MA.
    pub coding: u8,
    pub lang: String,
}

impl Audio {
    pub fn lossless(&self) -> bool {
        matches!(self.coding, 0x80 | 0x83 | 0x86)
    }
}

#[derive(Clone, Debug)]
pub struct Title {
    pub playlist: u32,
    pub duration: f64,
    pub clips: Vec<Clip>,
    /// (start on the playlist's timeline, length), seconds.
    pub chapters: Vec<(f64, f64)>,
    pub audio: Vec<Audio>,
}

impl Title {
    /// Timestamp offset where the playlist is at `secs`: a packet's time minus this is its
    /// place on the playlist's timeline.
    pub fn offset_at(&self, secs: f64) -> f64 {
        let clip = self.clips.iter().rev().find(|c| c.start <= secs + 0.001).or(self.clips.first());
        clip.map(|c| c.in_time - c.start).unwrap_or(0.0)
    }

    /// Songs: the chapters, with a stub of under two seconds at the end folded into the one
    /// before. A playlist without chapters is one song. At most 99 (the subtrack numbering).
    pub fn songs(&self) -> Vec<(f64, f64)> {
        let mut out: Vec<(f64, f64)> = self.chapters.iter().copied().filter(|c| c.1 > 0.0).collect();
        if out.is_empty() {
            return vec![(0.0, self.duration)];
        }
        if out.len() > 1 && out.last().is_some_and(|c| c.1 < 2.0) {
            let last = out.pop().unwrap();
            out.last_mut().unwrap().1 += last.1;
        }
        if out.len() > 99 {
            let tail: f64 = out[98..].iter().map(|c| c.1).sum();
            out.truncate(99);
            out[98].1 = tail;
        }
        out
    }
}

pub struct Disc {
    pub name: String,
    /// The playlists worth listing, longest first.
    pub titles: Vec<Title>,
}

/// Where libbluray opens the disc: the ISO itself, or the folder holding BDMV/.
pub fn root(path: &str) -> String {
    if is_folder_disc(path) {
        Path::new(path).parent().and_then(Path::parent).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        path.to_string()
    }
}

/// A Blu-ray folder is added by its BDMV/index.bdmv.
pub fn is_folder_disc(path: &str) -> bool {
    let p = Path::new(path);
    p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("index.bdmv"))
        && p.parent().and_then(Path::file_name).is_some_and(|n| n.eq_ignore_ascii_case("BDMV"))
}

/// The FFmpeg URL of a disc.
pub fn url(path: &str) -> String {
    format!("bluray:{}", root(path))
}

static KNOWN: Mutex<Option<HashMap<String, bool>>> = Mutex::new(None);

/// Is this ISO (or BDMV folder) a Blu-ray disc? Remembered per path.
pub fn is_bluray(path: &str) -> bool {
    if is_folder_disc(path) {
        return true;
    }
    if !path.to_lowercase().ends_with(".iso") {
        return false;
    }
    if let Some(&known) = KNOWN.lock().unwrap().get_or_insert_with(HashMap::new).get(path) {
        return known;
    }
    let yes = Handle::open(path).is_ok();
    // An image that can't be reached now (its share isn't mounted, say) may be one after all.
    if !yes && crate::vfs::File::open(path).is_err() {
        return false;
    }
    KNOWN.lock().unwrap().get_or_insert_with(HashMap::new).insert(path.to_string(), yes);
    yes
}

/// Playlists shorter than this are menus, loops and trailers.
const MIN_TITLE_SECS: u32 = 60;

pub fn open_disc(path: &str) -> Result<Disc> {
    let bd = Handle::open(path)?;
    // Every playlist: libbluray's own filter drops a copy of a playlist that has the chapter
    // marks (music discs often mark songs only in a second playlist of the same clip).
    let n = unsafe { bd_get_titles(bd.0, 0, MIN_TITLE_SECS) };
    let mut all: Vec<Title> = (0..n).filter_map(|i| bd.title(unsafe { bd_get_title_info(bd.0, i, 0) })).collect();
    // No audio, or a clip played over and over (a menu's background loop): not music.
    all.retain(|t| {
        let mut ids: Vec<&str> = t.clips.iter().map(|c| c.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        !t.audio.is_empty() && ids.len() == t.clips.len()
    });
    // Longest first; of playlists as long, the one with the most chapters.
    all.sort_by(|a, b| {
        (b.duration.round() as u64)
            .cmp(&(a.duration.round() as u64))
            .then(b.chapters.len().cmp(&a.chapters.len()))
            .then(a.playlist.cmp(&b.playlist))
    });
    // The longest playlist, then any other that plays clips not already covered (a second
    // album, a bonus concert); a song-by-song playlist of the same clips adds nothing.
    let mut seen = std::collections::HashSet::new();
    let mut titles = Vec::new();
    for t in all {
        if t.clips.iter().any(|c| !seen.contains(&c.id)) {
            seen.extend(t.clips.iter().map(|c| c.id.clone()));
            titles.push(t);
        }
    }
    Ok(Disc { name: bd.name(), titles })
}

/// Why an encrypted disc can't be played. libbluray uses libaacs by itself when it is
/// installed (barfoo doesn't come with it) and says how that went.
pub fn encryption(path: &str) -> String {
    let info = Handle::open(path).ok().and_then(|bd| unsafe { bd_get_disc_info(bd.0).as_ref() }.map(|i| {
        let aacs = (i.libaacs_detected != 0, i.aacs_handled != 0, i.aacs_error_code);
        (aacs, i.bdplus_detected != 0 && i.bdplus_handled == 0)
    }));
    let why = match info {
        Some((aacs, bdplus)) => encryption_reason(aacs, bdplus),
        None => "it couldn't be decrypted",
    };
    format!("the disc is encrypted (AACS copy protection): {why}")
}

/// `aacs`: whether libaacs was found, whether it opened the disc, and its error code
/// (BD_AACS_* in bluray.h). `bdplus`: the disc has BD+ protection that nothing handles.
fn encryption_reason((found, handled, code): (bool, bool, c_int), bdplus: bool) -> &'static str {
    match code {
        _ if !found => "reading it needs libaacs, which isn't installed",
        _ if handled && bdplus => "it also has BD+ protection, which needs libbdplus",
        _ if handled => "libaacs opened it, but its music still couldn't be read",
        -1 => "libaacs found its key files missing or damaged",
        -2 => "libaacs is installed but has no key file (KEYDB.cfg)",
        -3 => "libaacs is installed but has no key for this disc",
        -4 | -5 => "libaacs is installed but has no valid certificate",
        -6 => "libaacs couldn't get what it needs from the disc drive",
        _ => "libaacs is installed but couldn't decrypt it",
    }
}

/// Files from the disc (relative to its root, e.g. "BDMV/PLAYLIST/00000.mpls").
pub fn read_files(path: &str, names: &[String]) -> Result<Vec<Vec<u8>>> {
    let bd = Handle::open(path)?;
    names.iter().map(|n| bd.read_file(n).ok_or_else(|| anyhow!("{n} missing on {path}"))).collect()
}

pub fn subtrack(playlist: u32, stream: usize, chapter: usize) -> u32 {
    playlist * 4000 + stream as u32 * 100 + chapter as u32
}

/// (playlist, stream, chapter) of a subtrack.
pub fn locate(subtrack: u32) -> (u32, usize, usize) {
    (subtrack / 4000, (subtrack % 4000 / 100) as usize, (subtrack % 100) as usize)
}

/// Byte positions for times on a playlist, from libbluray's entry-point maps, for seeking
/// FFmpeg's demuxer (which reads the same playlist byte for byte).
pub struct Seeker {
    bd: Handle,
    pub title: Title,
}

impl Seeker {
    pub fn new(path: &str, playlist: u32) -> Result<Self> {
        let bd = Handle::open(path)?;
        let title = bd.title(unsafe { bd_get_playlist_info(bd.0, playlist, 0) }).ok_or_else(|| anyhow!("playlist {playlist:05} missing"))?;
        // libbluray wants the title list read before a playlist is picked.
        unsafe { bd_get_titles(bd.0, 0, 0) };
        if unsafe { bd_select_playlist(bd.0, playlist) } == 0 {
            bail!("playlist {playlist:05} can't be selected");
        }
        Ok(Seeker { bd, title })
    }

    /// The byte position to read from for `secs` (an entry point at or before it), and the
    /// timestamp offset there.
    pub fn locate(&mut self, secs: f64) -> Result<(i64, f64)> {
        let pos = unsafe { bd_seek_time(self.bd.0, (secs.max(0.0) * 90000.0) as u64) };
        if pos < 0 {
            bail!("seek failed");
        }
        let at = unsafe { bd_tell_time(self.bd.0) } as f64 / 90000.0;
        Ok((pos, self.title.offset_at(at)))
    }

    /// Move an FFmpeg input (opened on this playlist) to `secs`; returns the timestamp offset.
    pub fn seek(&mut self, ictx: &mut ffmpeg_next::format::context::Input, secs: f64) -> Result<f64> {
        let (pos, offset) = self.locate(secs)?;
        unsafe {
            let ctx = ictx.as_mut_ptr();
            if ffmpeg_next::ffi::avio_seek((*ctx).pb, pos, libc::SEEK_SET) < 0 {
                bail!("seek failed");
            }
            ffmpeg_next::ffi::avformat_flush(ctx);
        }
        Ok(offset)
    }
}

/// One playlist of a disc on a share, read for FFmpeg as its `bluray:` protocol reads one:
/// the playlist's transport stream, byte for byte, so `Seeker` positions hold for it too.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
struct BdStream(Handle);

impl std::io::Read for BdStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = unsafe { bd_read(self.0 .0, buf.as_mut_ptr(), buf.len().min(c_int::MAX as usize) as c_int) };
        if n < 0 {
            return Err(std::io::Error::other("Blu-ray read failed"));
        }
        Ok(n as usize)
    }
}

impl std::io::Seek for BdStream {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        let bd = self.0 .0;
        let pos = match to {
            std::io::SeekFrom::Start(p) => p as i64,
            std::io::SeekFrom::Current(d) => unsafe { bd_tell(bd) as i64 + d },
            std::io::SeekFrom::End(d) => unsafe { bd_get_title_size(bd) as i64 + d },
        };
        if pos < 0 {
            return Err(std::io::Error::other("seek before the start"));
        }
        let at = unsafe { bd_seek(bd, pos as u64) };
        if at < 0 { Err(std::io::Error::other("Blu-ray seek failed")) } else { Ok(at as u64) }
    }
}

/// FFmpeg input on one playlist of a disc (all its streams).
pub fn ffmpeg_input(path: &str, playlist: u32) -> Result<ffmpeg_next::format::context::Input> {
    if crate::vfs::is_remote(path) {
        let bd = Handle::open(path)?;
        // libbluray wants the title list read before a playlist is picked.
        unsafe { bd_get_titles(bd.0, 0, 0) };
        if unsafe { bd_select_playlist(bd.0, playlist) } == 0 {
            bail!("playlist {playlist:05} can't be selected");
        }
        let io = ffmpeg_next::format::context::StreamIo::from_read_seek(BdStream(bd)).map_err(|e| anyhow!("open {path}: {e}"))?;
        return ffmpeg_next::format::input_from_stream(io, None, None).map_err(|e| anyhow!("open {path}: {e}"));
    }
    let mut opts = ffmpeg_next::Dictionary::new();
    opts.set("playlist", &playlist.to_string());
    ffmpeg_next::format::input_with_dictionary(&url(path), opts).map_err(|e| anyhow!("open {path}: {e}"))
}

/// FFmpeg input on one playlist, and the stream carrying one of its audio streams (by PID;
/// a TrueHD stream's AC-3 core shares the PID and is passed over). Other streams are skipped.
pub fn open_input(path: &str, playlist: u32, pid: u16) -> Result<(ffmpeg_next::format::context::Input, usize)> {
    let mut ictx = ffmpeg_input(path, playlist)?;
    let idx = ictx
        .streams()
        .filter(|s| s.id() == pid as i32 && s.parameters().medium() == ffmpeg_next::media::Type::Audio)
        .max_by_key(|s| s.parameters().id() != ffmpeg_next::codec::Id::AC3)
        .map(|s| s.index())
        .ok_or_else(|| anyhow!("audio stream {pid:#x} missing on {path}"))?;
    for i in 0..ictx.nb_streams() as usize {
        if i != idx {
            unsafe { (**(*ictx.as_mut_ptr()).streams.add(i)).discard = ffmpeg_next::ffi::AVDiscard::AVDISCARD_ALL };
        }
    }
    Ok((ictx, idx))
}

#[cfg(test)]
mod tests {
    use super::encryption_reason;

    #[test]
    fn encryption_reasons() {
        // Without libaacs nothing else libbluray reports means anything.
        assert!(encryption_reason((false, false, 0), true).contains("isn't installed"));
        assert!(encryption_reason((true, false, -2), false).contains("KEYDB.cfg"));
        assert!(encryption_reason((true, false, -3), false).contains("no key for this disc"));
        assert!(encryption_reason((true, true, 0), true).contains("libbdplus"));
        assert!(encryption_reason((true, true, 0), false).contains("still couldn't be read"));
    }
}
