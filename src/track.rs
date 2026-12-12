/// One playlist entry with its cached metadata.
#[derive(Clone, Debug, Default)]
pub struct Track {
    pub id: i64,
    pub path: String,
    /// Track within a disc image (0 for ordinary files). SACD: 1000 + n for the multichannel area.
    pub subtrack: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track_no: String,
    pub year: String,
    /// Album artist from the tags (empty when there is none; `artist` then stands in).
    pub album_artist: String,
    /// Disc number ("1", "2"...; empty when the tags don't say).
    pub disc: String,
    pub duration: f64,
    pub codec: String,
    pub rate: u32,
    pub bits: u8,
    pub channels: u16,
    /// Time range within the file, for cue-sheet tracks (`end` 0.0 = whole file).
    pub start: f64,
    pub end: f64,
    pub genre: String,
    pub composer: String,
    pub comment: String,
    /// Average bitrate in kbit/s (0 when unknown).
    pub bitrate: u32,
    /// Size in bytes (for disc-image and cue tracks, this track's share).
    pub size: u64,
    /// ReplayGain as tagged ("-6.54 dB", "0.987654"; empty when absent).
    pub track_gain: String,
    pub track_peak: String,
    pub album_gain: String,
    pub album_peak: String,
}

impl Track {
    pub fn display_title(&self) -> String {
        if !self.title.is_empty() {
            return self.title.clone();
        }
        std::path::Path::new(&self.path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.clone())
    }
}

pub fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}
