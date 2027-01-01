//! Configuration. Choices that depend on the machine and the network (the music folders, the
//! ALSA device, the DLNA renderer) are set in the Settings window (right-click > Settings)
//! and kept in `$XDG_CONFIG_HOME/barfoo/config` (normally `~/.config/barfoo/config`; on Windows
//! `%APPDATA%\barfoo\config`), one `key = value` per line. Environment variables override them:
//! BARFOO_LIBRARY, BARFOO_DEVICE, BARFOO_RENDERER, BARFOO_ATMOS, BARFOO_THREADED, BARFOO_OUTPUT. The rest of the settings
//! below are fixed: change them here and rebuild.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// Output (ALSA) buffer length in milliseconds.
pub const BUFFER_MS: u32 = 500;

/// Send AC3, E-AC3 (incl. Atmos), DTS, DTS-HD and TrueHD (incl. Atmos) to the amp as an
/// untouched bitstream whenever the HDMI sink advertises the format; otherwise decode to PCM.
/// false = always decode.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub const PASSTHROUGH: bool = true;

/// TCP port barfoo serves tracks to the renderer on (must be reachable from the renderer).
pub const DLNA_PORT: u16 = 8973;

/// Highest PCM rate sent over DLNA. Faster material is divided down by a whole number to fit
/// (a Sony TA-AN1000 is silent above 192 kHz). Local playback has its own rate setting.
pub const DLNA_MAX_RATE: u32 = 192_000;

/// Over DLNA, send SACD ISO tracks, DST-compressed DFF files and DSD64 in WavPack as native DSD
/// (unpacked and packaged as DSF on the fly) instead of converting them to PCM.
pub const DLNA_NATIVE_DSD: bool = true;

/// PCM rate for DSD sources (DSD64 and up, 44.1 kHz family; the 48 kHz family gets 192000).
pub const DSD_PCM_RATE: u32 = 176400;

/// Gain applied to DSD-derived PCM. SACD's 0 dB reference sits 6 dB below PCM full scale, so
/// 0.0 never clips; 6.0 matches PCM loudness but can clip hot discs.
pub const DSD_GAIN_DB: f64 = 0.0;

/// ALSA device for the System output: PipeWire's ALSA plugin, which hands the stream to
/// PipeWire to convert for whatever the desktop's sink is. On Windows and macOS, the default
/// device through the system's mixer (the device name "default" is the same one, used exclusively). On
/// Android, AAudio's shared stream.
pub const PIPEWIRE_DEVICE: &str = if cfg!(any(windows, target_os = "macos")) { "system" } else { "pipewire" };

/// Port of the remote-control API used by the companion app (advertised over mDNS).
pub const REMOTE_PORT: u16 = 8974;

/// File extensions picked up when adding folders.
pub const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "mp2", "m4a", "aac", "ac3", "eac3", "ec3", "dts", "dtshd", "thd", "truehd",
    "mlp", "ape", "wv", "wav", "wave", "w64", "aif", "aiff", "aifc", "dsf", "dff", "ogg", "oga", "opus", "tta",
    "mka", "tak", "wma", "mpc", "iso", "cue",
];

/// A base folder: the XDG variable if set, else Windows' own, else `rest` in the home directory, or what macOS has for both.
fn base_dir(xdg: &str, windows: &str, rest: &str) -> PathBuf {
    std::env::var_os(xdg)
        .or_else(|| std::env::var_os(windows).filter(|_| cfg!(windows)))
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(if cfg!(target_os = "macos") { "Library/Application Support" } else { rest }))
}

fn config_home() -> PathBuf {
    base_dir("XDG_CONFIG_HOME", "APPDATA", ".config")
}

/// Where the settings file is (it need not exist).
pub fn path() -> PathBuf {
    config_home().join("barfoo/config")
}

/// Local playback only. Zero keeps the original PCM rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Resampling {
    pub rate: u32,
    pub precision: u8,
    pub keep_lower: bool,
}

pub const PRECISIONS: [u8; 5] = [16, 20, 24, 28, 32];

impl Default for Resampling {
    fn default() -> Self {
        Self { rate: 0, precision: 28, keep_lower: true }
    }
}

impl Resampling {
    pub fn output_rate(self, source: u32) -> u32 {
        if self.rate == 0 || self.keep_lower && source < self.rate { source } else { self.rate }
    }
}

/// The machine-specific settings, as the Settings window edits them (before any environment
/// variable overrides them).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    /// Library folders as written (`~` allowed). Empty: the user's music folder.
    pub library: Vec<String>,
    /// ALSA device. Empty: the HDMI output whose ELD advertises the most capability.
    pub device: String,
    /// DLNA renderer name or model: the one last chosen as the output in the window. Empty: the first found.
    pub dlna_renderer: String,
    /// The renderers found by searching the network, each offered as an output.
    pub dlna_devices: Vec<crate::dlna::Device>,
    /// The user's own names for renderers: (`Device::id`, name). Only for showing: everything
    /// else goes by the id, or the name the device gives itself.
    pub dlna_names: Vec<(String, String)>,
    /// Logins for SMB shares read by barfoo itself (Android): (`//server/share`, user, password).
    pub smb_logins: Vec<(String, String, String)>,
    /// NFS exports read by barfoo itself (Android): `//server/export`.
    pub nfs_exports: Vec<String>,
    /// What Dolby Atmos in TrueHD is rendered for, as in `atmos::LAYOUTS`. Empty: it isn't, and the
    /// stream's ordinary channels are played.
    pub atmos: String,
    /// Playing a track keeps to one thread, instead of sharing heavy work out over several.
    pub one_thread: bool,
    /// The rate of the PCM made of DSD for this computer's outputs, one of `convert::RATES`. 0: 176.4 kHz, or
    /// 192 kHz for the 48 kHz family.
    pub dsd_rate: u32,
    pub resampling: Resampling,
}

impl Settings {
    fn from_text(text: &str) -> Self {
        let mut s = Settings::default();
        for (k, raw) in parse(text) {
            let v = raw.trim_end().to_string();
            match k.as_str() {
                "library" if !v.is_empty() => s.library.push(v),
                "device" => s.device = v,
                "dlna_renderer" => s.dlna_renderer = v,
                "atmos" if crate::atmos::known(&v) => s.atmos = v,
                "threaded" => s.one_thread = is_off(&v),
                "dsd_rate" => s.dsd_rate = v.parse().ok().filter(|r| crate::convert::RATES.contains(r)).unwrap_or(0),
                "resample_rate" => s.resampling.rate = v.parse().ok().filter(|r| crate::convert::RATES.contains(r)).unwrap_or(0),
                "resample_precision" => s.resampling.precision = v.parse().ok().filter(|b| PRECISIONS.contains(b)).unwrap_or(28),
                "resample_keep_lower" => s.resampling.keep_lower = !is_off(&v),
                "nfs_export" if !v.is_empty() => s.nfs_exports.push(v),
                // These end in a field that may be empty or end in a space (a password, a
                // name): split as written, before anything is trimmed from the end.
                "smb_login" => {
                    let mut f = raw.splitn(3, " | ");
                    if let (Some(share), Some(user), Some(pw)) = (f.next(), f.next(), f.next()) {
                        s.smb_logins.push((share.into(), user.into(), pw.into()));
                    }
                }
                "dlna_device" => {
                    if let Some((id, name)) = raw.split_once(" | ") {
                        s.dlna_devices.push(crate::dlna::Device { id: id.into(), name: name.into() });
                    }
                }
                "dlna_name" => {
                    if let Some((id, name)) = raw.split_once(" | ") {
                        s.dlna_names.push((id.into(), name.into()));
                    }
                }
                _ => {}
            }
        }
        s
    }

    fn to_text(&self) -> String {
        let mut t = String::from("# barfoo settings, written by its Settings window (right-click > Settings).\n");
        for l in &self.library {
            t += &format!("library = {l}\n");
        }
        if !self.device.is_empty() {
            t += &format!("device = {}\n", self.device);
        }
        if !self.dlna_renderer.is_empty() {
            t += &format!("dlna_renderer = {}\n", self.dlna_renderer);
        }
        if !self.atmos.is_empty() {
            t += &format!("atmos = {}\n", self.atmos);
        }
        if self.one_thread {
            t += "threaded = off\n";
        }
        if self.dsd_rate != 0 {
            t += &format!("dsd_rate = {}\n", self.dsd_rate);
        }
        if self.resampling.rate != 0 {
            t += &format!("resample_rate = {}\n", self.resampling.rate);
        }
        if self.resampling.precision != 28 {
            t += &format!("resample_precision = {}\n", self.resampling.precision);
        }
        if !self.resampling.keep_lower {
            t += "resample_keep_lower = off\n";
        }
        // Ids and names come from the network: nothing in them may start a line of its own.
        let pair = |id: &str, name: &str| format!("{id} | {name}").replace(|c: char| c.is_control(), " ");
        for d in &self.dlna_devices {
            t += &format!("dlna_device = {}\n", pair(&d.id, &d.name));
        }
        for (id, name) in &self.dlna_names {
            t += &format!("dlna_name = {}\n", pair(id, name));
        }
        for (share, user, pw) in &self.smb_logins {
            t += &format!("smb_login = {share} | {user} | {pw}\n");
        }
        for e in &self.nfs_exports {
            t += &format!("nfs_export = {e}\n");
        }
        t
    }
}

static SETTINGS: RwLock<Option<Settings>> = RwLock::new(None);

/// The settings as saved (read from the file the first time).
pub fn settings() -> Settings {
    kept().unwrap_or_else(|e| {
        static TOLD: std::sync::Once = std::sync::Once::new();
        TOLD.call_once(|| crate::errlog::report(&path().to_string_lossy(), &format!("the settings can't be read: {e}")));
        Settings::default()
    })
}

fn kept() -> std::io::Result<Settings> {
    if let Some(s) = SETTINGS.read().unwrap().as_ref() {
        return Ok(s.clone());
    }
    // Locked while reading, so that an older text can't replace what `save` puts here meanwhile.
    let mut kept = SETTINGS.write().unwrap();
    if let Some(s) = kept.as_ref() {
        return Ok(s.clone());
    }
    Ok(kept.insert(read(&path())?).clone())
}

/// Those in a file; without it, what they are at first.
fn read(p: &Path) -> std::io::Result<Settings> {
    match std::fs::read(p) {
        // A letter in another encoding costs the value it is in, not all of them.
        Ok(t) => Ok(Settings::from_text(&String::from_utf8_lossy(&t))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(e),
    }
}

/// Read the settings file again the next time they are asked for (another program, the
/// Android app, changed it).
pub fn reload() {
    *SETTINGS.write().unwrap() = None;
}

/// Change the settings, save them to the file and use them from now on. Where they can't be read nothing is written over them.
pub fn change(f: impl FnOnce(&mut Settings)) -> std::io::Result<()> {
    // One at a time: of two each would write what it had read before the other's change.
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = kept()?;
    f(&mut s);
    put(&path(), &s.to_text())?;
    *SETTINGS.write().unwrap() = Some(s);
    Ok(())
}

/// Write a small file: beside it, and renamed once that is on the disk, so that there is never half of one.
pub fn put(p: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = p.with_extension("new");
    let mut f = std::fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut f, text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, p)
}

thread_local! {
    static ATMOS: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// What Atmos is to be rendered for; empty when it isn't.
pub fn atmos() -> String {
    if let Some(a) = ATMOS.with_borrow(Clone::clone) {
        return a;
    }
    overridden("BARFOO_ATMOS").filter(|a| a.is_empty() || crate::atmos::known(a)).unwrap_or_else(|| settings().atmos)
}

/// Do something with this instead of the setting, on this thread.
pub fn with_atmos<T>(layout: &str, f: impl FnOnce() -> T) -> T {
    let before = ATMOS.replace(Some(layout.to_string()));
    let result = f();
    ATMOS.set(before);
    result
}

/// Whether playing a track may use several threads.
pub fn threaded() -> bool {
    overridden("BARFOO_THREADED").map_or_else(|| !settings().one_thread, |v| !is_off(&v))
}

fn is_off(value: &str) -> bool {
    value.eq_ignore_ascii_case("off")
}

/// The environment variable overriding a setting, when it is set.
pub fn overridden(env: &str) -> Option<String> {
    std::env::var(env).ok()
}

/// The `key = value` lines: keys in lower case, each value from its first character after
/// the `=` to the end of the line as written.
fn parse(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim_start().to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

/// A command-line tool to run. On Windows it gets no console window of its own, which would
/// otherwise pop up for each one while the player's window is open.
pub fn tool(name: &str) -> std::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut c = std::process::Command::new(name);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default())
}

/// `~/x` and `~` mean the home directory.
pub fn expand(p: &str) -> PathBuf {
    match p.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(std::path::is_separator) => home().join(rest.trim_start_matches(std::path::is_separator)),
        _ => PathBuf::from(p),
    }
}

/// ALSA playback device (`device`, BARFOO_DEVICE). Unset picks the HDMI output whose ELD
/// advertises the most capability.
pub fn device() -> String {
    let d = overridden("BARFOO_DEVICE").unwrap_or_else(|| settings().device);
    if !d.trim().is_empty() {
        return d.trim().to_string();
    }
    crate::output::auto_device().unwrap_or_else(|| "default".to_string())
}

/// DLNA renderer to use (`dlna_renderer`, BARFOO_RENDERER): matched against its name and model.
/// Empty, the default, takes the first renderer found.
pub fn dlna_renderer() -> String {
    overridden("BARFOO_RENDERER").unwrap_or_else(|| settings().dlna_renderer).trim().to_string()
}

/// The renderer found by searching that `dlna_renderer` names.
pub fn dlna_device() -> Option<crate::dlna::Device> {
    let named = dlna_renderer().to_lowercase();
    settings().dlna_devices.into_iter().find(|d| !named.is_empty() && d.name.to_lowercase().contains(&named))
}

/// What to call the renderer `id`: the user's name for it, else its own.
pub fn dlna_label(id: &str, own: &str) -> String {
    settings().dlna_names.into_iter().find(|(i, _)| i == id).map_or_else(|| own.to_string(), |(_, n)| n)
}

pub fn data_dir() -> PathBuf {
    let dir = base_dir("XDG_DATA_HOME", "LOCALAPPDATA", ".local/share").join("barfoo");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Folders the companion app may browse and add from (BARFOO_LIBRARY: separated by ':', on Windows by ';').
/// Default: the user's music folder.
pub fn library() -> Vec<PathBuf> {
    let given = match overridden("BARFOO_LIBRARY") {
        Some(v) => v.split(if cfg!(windows) { ';' } else { ':' }).map(str::to_string).collect(),
        None => settings().library,
    };
    let dirs = folders(&given);
    if dirs.is_empty() {
        vec![music_dir()]
    } else {
        dirs
    }
}

/// The folders written so, each once: one may be there as `~/x` and in full, or with a separator at its end.
fn folders(written: &[String]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in written.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).map(expand) {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

/// The login for an SMB share (`smb_login`): (user, password). None: connect as a guest.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn smb_login(server: &str, share: &str) -> Option<(String, String)> {
    let want = format!("//{server}/{share}");
    settings().smb_logins.into_iter().find(|(s, _, _)| s.trim_end_matches('/').eq_ignore_ascii_case(&want)).map(|(_, u, p)| (u, p))
}

/// The NFS exports set for a server (`nfs_export = //server/export`), as `/export`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn nfs_exports(server: &str) -> Vec<String> {
    settings()
        .nfs_exports
        .iter()
        .filter_map(|e| e.strip_prefix("//")?.split_once('/'))
        .filter(|(s, _)| s.eq_ignore_ascii_case(server))
        .map(|(_, e)| format!("/{e}"))
        .collect()
}

/// XDG_MUSIC_DIR from `user-dirs.dirs`, else ~/Music.
pub fn music_dir() -> PathBuf {
    std::fs::read_to_string(config_home().join("user-dirs.dirs"))
        .ok()
        .and_then(|t| {
            let line = t.lines().find(|l| l.trim_start().starts_with("XDG_MUSIC_DIR="))?;
            let v = line.split_once('=')?.1.trim().trim_matches('"');
            Some(PathBuf::from(v.replace("$HOME", &home().to_string_lossy())))
        })
        .unwrap_or_else(|| home().join("Music"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_settings() {
        let p = parse("# comment\nlibrary = ~/Music\n\nLibrary=/mnt/a\ndlna_renderer =\nnonsense\n");
        let lib: Vec<&str> = p.iter().filter(|(k, _)| k == "library").map(|(_, v)| v.as_str()).collect();
        assert_eq!(lib, ["~/Music", "/mnt/a"]);
        assert!(p.iter().any(|(k, v)| k == "dlna_renderer" && v.is_empty()));
        assert_eq!(p.len(), 3);
    }

    #[test]
    fn settings_round_trip() {
        let s = Settings { library: vec!["~/Music".into(), "/mnt/a b #2".into()], device: "hw:0,3".into(), dlna_renderer: "My Amp".into(), dlna_devices: vec![crate::dlna::Device { id: "uuid:1-2".into(), name: "My Amp = big | loud (X1)".into() }], dlna_names: vec![("uuid:1-2".into(), "Den | é = 1".into())], smb_logins: vec![("//nas/music".into(), "me".into(), "p | w = 2".into())], nfs_exports: vec!["//nas/srv/music".into()], atmos: "7.1.4".into(), one_thread: true, dsd_rate: 192000, resampling: Resampling { rate: 96000, precision: 32, keep_lower: false } };
        assert_eq!(Settings::from_text(&s.to_text()), s);
        let odd = Settings { dlna_devices: vec![crate::dlna::Device { id: "a".into(), name: "b\ndevice = c".into() }], ..Default::default() };
        assert_eq!(Settings::from_text(&odd.to_text()).device, "");
        assert_eq!(Settings::from_text(&Settings::default().to_text()), Settings::default());
        // A last field that is empty or ends in a space comes back as it went.
        let ends = Settings {
            dlna_devices: vec![crate::dlna::Device { id: "uuid:3".into(), name: "".into() }],
            dlna_names: vec![("uuid:3".into(), "Den ".into())],
            smb_logins: vec![("//nas/a".into(), "me".into(), "".into()), ("//nas/b".into(), "".into(), " pw ".into())],
            ..Default::default()
        };
        assert_eq!(Settings::from_text(&ends.to_text()), ends);
        assert_eq!(Settings::from_text("library = /mnt/a  \n").library, ["/mnt/a"]);
        assert_eq!(Settings::from_text("atmos = 9.9\n").atmos, "");
        assert!(Settings::from_text("threaded = off\n").one_thread);
        assert!(!Settings::from_text("threaded = on\n").one_thread);
        assert_eq!(Settings::from_text("resample_rate = 12345\nresample_precision = 27\n").resampling, Resampling::default());
        assert_eq!(Settings::from_text("dsd_rate = 12345\n").dsd_rate, 0);
    }

    /// One letter that isn't UTF-8 costs only the value it is in, and a file that can't be read isn't one that isn't there.
    #[test]
    fn settings_out_of_reach() {
        let dir = crate::testing::Folder::new("settings");
        let p = dir.join("sub/config");
        assert_eq!(read(&p).unwrap(), Settings::default());
        put(&p, "device = a\n").unwrap();
        put(&p, "device = hw:1\nsmb_login = //nas/a | me | pw\n").unwrap();
        let text = [&std::fs::read(&p).unwrap()[..], b"library = /M\xfcsik\nlibrary = /b\n"].concat();
        std::fs::write(&p, text).unwrap();
        let s = read(&p).unwrap();
        assert_eq!((s.device.as_str(), s.smb_logins.len(), s.library[1].as_str()), ("hw:1", 1, "/b"));
        assert!(read(&dir).is_err(), "a folder");
        assert_eq!(std::fs::read_dir(dir.join("sub")).unwrap().count(), 1);
    }

    #[test]
    fn expands_home() {
        let h = home();
        assert_eq!(expand("~/Music"), h.join("Music"));
        assert_eq!(expand("~"), h);
        assert_eq!(expand("/srv/x"), PathBuf::from("/srv/x"));
        assert_eq!(expand("~bob/x"), PathBuf::from("~bob/x"));
    }

    #[test]
    fn a_folder_is_listed_once() {
        let full = home().join("Music").to_string_lossy().into_owned();
        let given = ["~/Music", &full, " /srv/x", "", "/srv/x/", "/srv/x y"].map(String::from);
        assert_eq!(folders(&given), [home().join("Music"), "/srv/x".into(), "/srv/x y".into()]);
    }
}
