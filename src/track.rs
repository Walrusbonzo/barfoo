/// One playlist entry with its cached metadata.
#[derive(Clone, Debug, Default)]
pub struct Track {
    pub id: i64,
    pub path: String,
    /// Track within a disc image or a cue sheet (0 for ordinary files). SACD: 1000 + n for the multichannel area.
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
    /// DSD in a WavPack file: listed as 8-bit samples at the rate of the DSD's bytes, which no
    /// PCM is.
    pub fn is_dsd_wavpack(&self) -> bool {
        self.codec == "wavpack" && self.bits == 8 && self.rate >= 352_800
    }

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

fn field(t: &Track, name: &str) -> Option<String> {
    Some(match name {
        "artist" => t.artist.clone(),
        "title" => t.display_title(),
        "album" => t.album.clone(),
        "year" | "date" => t.year.clone(),
        "codec" => t.codec.clone(),
        "path" | "file" => t.path.clone(),
        _ => return None,
    })
}

/// Does `t` match every term of `query`? Each word must appear somewhere in the track (artist,
/// title, album, year, codec or file path), ignoring case; `field:value` limits a word to one
/// field and a leading '-' excludes it. Shared by the search window and the companion app.
pub fn matches(t: &Track, query: &str) -> bool {
    let all = format!("{} {} {} {} {} {}", t.artist, t.display_title(), t.album, t.year, t.codec, t.path).to_lowercase();
    query.split_whitespace().all(|term| {
        let (negate, term) = match term.strip_prefix('-') {
            Some(rest) if !rest.is_empty() => (true, rest),
            _ => (false, term),
        };
        let term = term.to_lowercase();
        let found = match term.split_once(':') {
            Some((f, v)) if !v.is_empty() => match field(t, f) {
                Some(text) => text.to_lowercase().contains(v),
                None => all.contains(&term),
            },
            _ => all.contains(&term),
        };
        found != negate
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query() {
        let t = Track { artist: "Pink Floyd".into(), title: "Time".into(), album: "The Dark Side of the Moon".into(), year: "1973".into(), codec: "flac".into(), path: "/m/pf/04 Time.flac".into(), ..Default::default() };
        assert!(matches(&t, "pink time"));
        assert!(matches(&t, "FLOYD 1973"));
        assert!(matches(&t, "album:dark"));
        assert!(!matches(&t, "artist:dark"));
        assert!(!matches(&t, "floyd -moon"));
        assert!(matches(&t, "floyd -wall"));
        assert!(!matches(&t, "zeppelin"));
    }
}
