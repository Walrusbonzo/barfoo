//! Configuration. Choices that depend on the machine and the network (the music folders, the
//! ALSA device, the DLNA renderer) are set in the Settings window (right-click > Configuration)
//! and kept in `$XDG_CONFIG_HOME/barfoo/config` (normally `~/.config/barfoo/config`), one
//! `key = value` per line. Environment variables override them: BARFOO_LIBRARY,
//! BARFOO_DEVICE, BARFOO_RENDERER. The rest of the settings below are fixed: change them here
//! and rebuild.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use std::path::PathBuf;
use std::sync::RwLock;

/// Output (ALSA) buffer length in milliseconds.
pub const BUFFER_MS: u32 = 500;

/// Send AC3, E-AC3 (incl. Atmos), DTS, DTS-HD and TrueHD (incl. Atmos) to the amp as an
/// untouched bitstream whenever the HDMI sink advertises the format; otherwise decode to PCM.
/// false = always decode.
pub const PASSTHROUGH: bool = true;


/// TCP port barfoo serves tracks to the renderer on (must be reachable from the renderer).
pub const DLNA_PORT: u16 = 8973;

/// Highest PCM rate sent over DLNA. Faster material is divided down by a whole number to fit
/// (renderers tested so far are silent above 192 kHz). HDMI output is never resampled.
pub const DLNA_MAX_RATE: u32 = 192_000;

/// Over DLNA, send SACD ISO tracks and DST-compressed DFF files as native DSD (unpacked and
/// packaged as DSF on the fly) instead of converting them to PCM.
pub const DLNA_NATIVE_DSD: bool = true;

/// PCM rate for DSD sources (DSD64 and up, 44.1 kHz family; the 48 kHz family gets 192000).
pub const DSD_PCM_RATE: u32 = 176400;

/// Gain applied to DSD-derived PCM. SACD's 0 dB reference sits 6 dB below PCM full scale, so
/// 0.0 never clips; 6.0 matches PCM loudness but can clip hot discs.
pub const DSD_GAIN_DB: f64 = 0.0;

/// ALSA device for the System output: PipeWire's ALSA plugin, which hands the stream to
/// PipeWire to convert for whatever the desktop's sink is.
pub const PIPEWIRE_DEVICE: &str = "pipewire";

/// Port of the remote-control API used by the companion app (advertised over mDNS).
pub const REMOTE_PORT: u16 = 8974;

/// File extensions picked up when adding folders.
pub const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "mp2", "m4a", "aac", "ac3", "eac3", "ec3", "dts", "dtshd", "thd", "truehd",
    "mlp", "ape", "wv", "wav", "w64", "aif", "aiff", "dsf", "dff", "ogg", "oga", "opus", "tta",
    "mka", "tak", "wma", "mpc", "iso", "cue",
];

fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"))
}

/// Where the settings file is (it need not exist).
pub fn path() -> PathBuf {
    config_home().join("barfoo/config")
}

/// The machine-specific settings, as the Settings window edits them (before any environment
/// variable overrides them).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    /// Library folders as written (`~` allowed). Empty: the user's music folder.
    pub library: Vec<String>,
    /// ALSA device. Empty: the HDMI output whose ELD advertises the most capability.
    pub device: String,
    /// DLNA renderer name or model. Empty: the first renderer found.
    pub dlna_renderer: String,
}

impl Settings {
    fn from_text(text: &str) -> Self {
        let mut s = Settings::default();
        for (k, v) in parse(text) {
            match k.as_str() {
                "library" if !v.is_empty() => s.library.push(v),
                "device" => s.device = v,
                "dlna_renderer" => s.dlna_renderer = v,
                _ => {}
            }
        }
        s
    }

    fn to_text(&self) -> String {
        let mut t = String::from("# barfoo settings, written by its Settings window (right-click > Configuration).\n");
        for l in &self.library {
            t += &format!("library = {l}\n");
        }
        if !self.device.is_empty() {
            t += &format!("device = {}\n", self.device);
        }
        if !self.dlna_renderer.is_empty() {
            t += &format!("dlna_renderer = {}\n", self.dlna_renderer);
        }
        t
    }
}

static SETTINGS: RwLock<Option<Settings>> = RwLock::new(None);

/// The settings as saved (read from the file the first time).
pub fn settings() -> Settings {
    if let Some(s) = SETTINGS.read().unwrap().as_ref() {
        return s.clone();
    }
    let s = std::fs::read_to_string(path()).map(|t| Settings::from_text(&t)).unwrap_or_default();
    *SETTINGS.write().unwrap() = Some(s.clone());
    s
}

/// Save the settings to the file and use them from now on.
pub fn save(s: &Settings) -> std::io::Result<()> {
    let p = path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Written beside it and renamed, so a failed write never leaves half a file.
    let tmp = p.with_extension("new");
    std::fs::write(&tmp, s.to_text())?;
    std::fs::rename(&tmp, &p)?;
    *SETTINGS.write().unwrap() = Some(s.clone());
    Ok(())
}

/// The environment variable overriding a setting, when it is set.
pub fn overridden(env: &str) -> Option<String> {
    std::env::var(env).ok()
}

fn parse(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// `~/x` and `~` mean the home directory.
pub fn expand(p: &str) -> PathBuf {
    match p.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => home().join(rest.trim_start_matches('/')),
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

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"));
    let dir = base.join("barfoo");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Folders the companion app may browse and add from (BARFOO_LIBRARY: separated by ':').
/// Default: the user's music folder.
pub fn library() -> Vec<PathBuf> {
    let given = match overridden("BARFOO_LIBRARY") {
        Some(v) => v.split(':').map(str::to_string).collect(),
        None => settings().library,
    };
    let dirs: Vec<PathBuf> = given.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).map(expand).collect();
    if dirs.is_empty() {
        vec![music_dir()]
    } else {
        dirs
    }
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
        let s = Settings { library: vec!["~/Music".into(), "/mnt/a b #2".into()], device: "hw:0,3".into(), dlna_renderer: "My Amp".into() };
        assert_eq!(Settings::from_text(&s.to_text()), s);
        assert_eq!(Settings::from_text(&Settings::default().to_text()), Settings::default());
    }
    #[test]
    fn expands_home() {
        let h = home();
        assert_eq!(expand("~/Music"), h.join("Music"));
        assert_eq!(expand("~"), h);
        assert_eq!(expand("/srv/x"), PathBuf::from("/srv/x"));
        assert_eq!(expand("~bob/x"), PathBuf::from("~bob/x"));
    }
}
