//! Fixed design configuration. There is no settings UI: change values here and rebuild.

use std::path::PathBuf;

/// ALSA playback device. `None` picks the HDMI output whose ELD advertises the most capability.
/// Can be overridden at runtime with the BARFOO_DEVICE environment variable.
pub const DEVICE: Option<&str> = None;

/// Output (ALSA) buffer length in milliseconds.
pub const BUFFER_MS: u32 = 500;

/// Send AC3, E-AC3 (incl. Atmos), DTS, DTS-HD and TrueHD (incl. Atmos) to the amp as an
/// untouched bitstream whenever the HDMI sink advertises the format; otherwise decode to PCM.
/// false = always decode.
pub const PASSTHROUGH: bool = true;

/// DLNA renderer to use: matched against its name and model (first one found otherwise).
pub const DLNA_RENDERER: &str = "TA-AN1000";

/// TCP port barfoo serves tracks to the renderer on (must be reachable from the renderer).
pub const DLNA_PORT: u16 = 8973;

/// Highest PCM rate sent over DLNA. Faster material is divided down by a whole number to fit
/// (the TA-AN1000 is silent above 192 kHz). HDMI output is never resampled.
pub const DLNA_MAX_RATE: u32 = 192_000;

/// Over DLNA, send SACD ISO tracks and DST-compressed DFF files as native DSD (unpacked and
/// packaged as DSF on the fly) instead of converting them to PCM.
pub const DLNA_NATIVE_DSD: bool = true;

/// PCM rate for DSD sources (DSD64 and up, 44.1 kHz family; the 48 kHz family gets 192000).
pub const DSD_PCM_RATE: u32 = 176400;

/// Gain applied to DSD-derived PCM. SACD's 0 dB reference sits 6 dB below PCM full scale, so
/// 0.0 never clips; 6.0 matches PCM loudness but can clip hot discs.
pub const DSD_GAIN_DB: f64 = 0.0;

/// When a disc (SACD or DVD-Audio) carries both a multichannel and a stereo version of the
/// same programme, add the multichannel tracks rather than the stereo ones.
pub const PREFER_MULTICHANNEL: bool = true;

/// ALSA device for the System output: PipeWire's ALSA plugin, which hands the stream to
/// PipeWire to convert for whatever the desktop's sink is.
pub const PIPEWIRE_DEVICE: &str = "pipewire";

/// Port of the remote-control API used by the companion app (advertised over mDNS).
pub const REMOTE_PORT: u16 = 8974;

/// Folders the companion app may browse and add from, relative to the home directory.
/// BARFOO_LIBRARY (absolute paths separated by ':') replaces the list.
pub const LIBRARY: &[&str] = &["NAS/Music", "NAS/Apex"];

/// File extensions picked up when adding folders.
pub const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "mp2", "m4a", "aac", "ac3", "eac3", "ec3", "dts", "dtshd", "thd", "truehd",
    "mlp", "ape", "wv", "wav", "w64", "aif", "aiff", "dsf", "dff", "ogg", "oga", "opus", "tta",
    "mka", "tak", "wma", "mpc", "iso", "cue",
];

pub fn device() -> String {
    if let Ok(d) = std::env::var("BARFOO_DEVICE") {
        return d;
    }
    if let Some(d) = DEVICE {
        return d.to_string();
    }
    crate::output::auto_device().unwrap_or_else(|| "default".to_string())
}

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"));
    let dir = base.join("barfoo");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn library() -> Vec<PathBuf> {
    if let Ok(v) = std::env::var("BARFOO_LIBRARY") {
        return v.split(':').filter(|s| !s.is_empty()).map(PathBuf::from).collect();
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    LIBRARY.iter().map(|d| home.join(d)).collect()
}
