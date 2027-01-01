//! M3U playlist files (.m3u, .m3u8): a text file naming one music file per line. Opening one
//! adds the files it names, in its order; tags are read from the files, not from the playlist.

use std::path::PathBuf;

/// What a playlist file names.
#[derive(Debug, Default)]
pub struct List {
    /// The files (and folders) that are there, in order. One named twice is in here twice.
    pub found: Vec<PathBuf>,
    /// Lines whose file isn't there.
    pub missing: Vec<String>,
    /// Internet addresses, which barfoo doesn't play.
    pub streams: usize,
    /// What only foobar2000 finds: in archives, on CDs and the like.
    pub others: usize,
}

impl List {
    /// What had to be left out, for the problem log; None when nothing was.
    pub fn problem(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(first) = self.missing.first() {
            let total = self.found.len() + self.missing.len();
            parts.push(format!("{} of {total} files not found, the first: {first}", self.missing.len()));
        }
        if self.streams > 0 {
            parts.push(format!("{} internet stream(s) left out: barfoo plays files only", self.streams));
        }
        if self.others > 0 {
            parts.push(format!("{} track(s) left out that aren't files of their own, as in archives or on CDs", self.others));
        }
        if parts.is_empty() && self.found.is_empty() {
            parts.push("the playlist file names no music".into());
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// Look for the files with these names, and note them as found or missing. Says for each whether it is there.
    pub fn locate(&mut self, dir: &str, names: Vec<String>) -> Vec<bool> {
        let found = locate_all(dir, &names);
        let there = found.iter().map(Option::is_some).collect();
        for (name, found) in names.into_iter().zip(found) {
            match found {
                Some(p) => self.found.push(p),
                None if name.starts_with('#') => {}
                None => self.missing.push(name),
            }
        }
        there
    }
}

pub fn is_m3u(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.ends_with(".m3u") || p.ends_with(".m3u8")
}

/// The text of a playlist file. UTF-8 or UTF-16 when it is that, else Windows-1252: what most
/// Windows programs write into a plain .m3u.
fn text(raw: &[u8]) -> String {
    let utf16 = |b: &[u8], unit: fn([u8; 2]) -> u16| {
        String::from_utf16_lossy(&b.chunks_exact(2).map(|c| unit([c[0], c[1]])).collect::<Vec<_>>())
    };
    match raw {
        [0xff, 0xfe, rest @ ..] => return utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => return utf16(rest, u16::from_be_bytes),
        _ => {}
    }
    let raw = raw.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(raw);
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => raw.iter().map(|b| windows_1252(*b)).collect(),
    }
}

/// Latin-1, but for 0x80 to 0x9f: curly quotes, dashes, the euro sign and so on.
fn windows_1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
        '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
    ];
    match b {
        0x80..=0x9f => HIGH[(b - 0x80) as usize],
        _ => b as char,
    }
}

/// The path in a `file:` address: `file:///C:/Music/a%20b.mp3`, `file:///music/me/a.mp3`,
/// `file://server/share/a.mp3`.
fn file_url(rest: &str) -> String {
    let rest = unescape(rest);
    let Some(after) = rest.strip_prefix("//") else { return rest };
    let after = after.strip_prefix("localhost/").map_or_else(|| after.to_string(), |p| format!("/{p}"));
    match after.strip_prefix('/') {
        // /C:/Music: the drive starts the path.
        Some(p) if p.as_bytes().get(1) == Some(&b':') => p.to_string(),
        Some(_) => after,
        None => format!("//{after}"),
    }
}

/// `%20` and the like, as in web addresses.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let digit = |i: usize| b.get(i).and_then(|c| (*c as char).to_digit(16));
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match (b[i], digit(i + 1), digit(i + 2)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// The file a line names, if it is there: as written, or beside the playlist file. A playlist
/// made on Windows has `\` between folders, which other systems don't take.
fn locate(dir: &str, name: &str) -> Option<PathBuf> {
    let at = |name: &str| {
        let p = if crate::vfs::is_remote(name) { name.to_string() } else { crate::vfs::join(dir, name) };
        let p = crate::vfs::exists(&p).then(|| PathBuf::from(p))?;
        // Windows: `C:\Lists\../Music/a.mp3` as `C:\Music\a.mp3`, the name the file has when it is
        // added by itself.
        Some(if cfg!(windows) { std::path::absolute(&p).unwrap_or(p) } else { p })
    };
    at(name).or_else(|| (!cfg!(windows) && name.contains('\\')).then(|| at(&name.replace('\\', "/"))).flatten())
}

/// The folder a playlist file is in, with the separator at its end.
pub fn folder(path: &str) -> &str {
    match path.rfind(|c| c == '/' || (cfg!(windows) && c == '\\')) {
        Some(i) => &path[..=i],
        None => "",
    }
}

/// Read a playlist file.
pub fn read(path: &str) -> anyhow::Result<List> {
    let raw = crate::vfs::read_small(path)?;
    let mut list = List::default();
    let mut names = Vec::new();
    for line in text(&raw).split(['\r', '\n']) {
        let line = line.trim().trim_matches('"');
        // #EXTM3U, #EXTINF and other remarks. The name of a file may begin so, too.
        let remark = line.starts_with("#EXT") || line.contains("://") || !crate::scan::is_audio(line.as_ref());
        if line.is_empty() || line.starts_with('#') && remark {
            continue;
        }
        let name = match line.split_once(':') {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("file") => file_url(rest),
            // One letter is a drive.
            Some((scheme, rest)) if scheme.len() > 1 && rest.starts_with("//") && !crate::vfs::is_remote(line) => {
                list.streams += 1;
                continue;
            }
            _ => line.to_string(),
        };
        names.push(name);
    }
    list.locate(folder(path), names);
    Ok(list)
}

/// `locate` for each name. Of many, several are looked for at once: on a share each takes a round trip or two.
fn locate_all(dir: &str, names: &[String]) -> Vec<Option<PathBuf>> {
    let threads = names.len().div_ceil(32).min(16);
    if threads < 2 {
        return names.iter().map(|n| locate(dir, n)).collect();
    }
    let mut found = vec![None; names.len()];
    let parts = std::sync::Mutex::new(names.chunks(32).zip(found.chunks_mut(32)));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let Some((names, found)) = parts.lock().unwrap().next() else { return };
                for (name, found) in names.iter().zip(found) {
                    *found = locate(dir, name);
                }
            });
        }
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own for a test, with these (empty) files in it.
    fn folder(name: &str, files: &[&str]) -> crate::testing::Folder {
        let dir = crate::testing::Folder::new(name);
        for f in files {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        }
        dir
    }

    fn names(l: &List) -> Vec<String> {
        l.found.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn names_are_recognised() {
        assert!(is_m3u("a.m3u") && is_m3u("C:\\x\\A.M3U8"));
        assert!(!is_m3u("a.mp3") && !is_m3u("m3u"));
    }

    #[test]
    fn order_remarks_and_missing_files() {
        let dir = folder("order", &["b.mp3", "sub/a.flac", "c.mp3"]);
        let list = dir.join("list.m3u");
        let whole = dir.join("c.mp3");
        std::fs::write(&list, format!("\u{feff}#EXTM3U\r\n#EXTINF:12,X - Y\r\nsub/a.flac\r\n\r\nb.mp3\r\ngone.mp3\r\n{}\r\nb.mp3\r\nhttp://radio.example/live\r\n", whole.display())).unwrap();
        let l = read(&list.to_string_lossy()).unwrap();
        assert_eq!(names(&l), ["a.flac", "b.mp3", "c.mp3", "b.mp3"]);
        assert_eq!((l.missing.as_slice(), l.streams), (["gone.mp3".to_string()].as_slice(), 1));
        assert!(l.problem().unwrap().starts_with("1 of 5 files not found, the first: gone.mp3; 1 internet"));
    }

    /// Many, some of them missing, are found in the order they are named in. A drive before two slashes is no internet address.
    #[test]
    fn many_lines() {
        let files: Vec<String> = (0..300).map(|i| format!("{i}.mp3")).collect();
        let dir = folder("many", &files.iter().map(String::as_str).collect::<Vec<_>>());
        let list = dir.join("list.m3u");
        let lines: Vec<String> = (0..1000).map(|i| format!("{}.mp3", i * 7 % 400)).collect();
        std::fs::write(&list, format!("{}\nQ://gone/x.mp3\n", lines.join("\n"))).unwrap();
        let l = read(&list.to_string_lossy()).unwrap();
        let (there, gone): (Vec<String>, Vec<String>) = lines.into_iter().partition(|n| files.contains(n));
        assert_eq!(names(&l), there);
        assert_eq!((&l.missing[..gone.len()], l.missing.len(), l.streams), (&gone[..], gone.len() + 1, 0));
    }

    /// A name that begins like a remark is one only where its file is there. Lines may end as on old Macs.
    #[test]
    fn numbers_and_remarks() {
        let dir = folder("remarks", &["#1's/01. One.mp3", "2.mp3", "#3.flac"]);
        let list = dir.join("list.m3u");
        std::fs::write(&list, "#EXTM3U\r#EXTINF:1,One.mp3\r#1's/01. One.mp3\r#2.mp3\r2.mp3\r#3.flac\r#3").unwrap();
        let l = read(&list.to_string_lossy()).unwrap();
        assert_eq!(names(&l), ["01. One.mp3", "2.mp3", "#3.flac"]);
        assert!(l.problem().is_none());
    }

    #[test]
    fn backslashes() {
        let dir = folder("slash", &["sub/a.flac"]);
        let list = dir.join("list.m3u");
        std::fs::write(&list, "sub\\a.flac\n.\\sub\\a.flac\n").unwrap();
        assert_eq!(names(&read(&list.to_string_lossy()).unwrap()), ["a.flac", "a.flac"]);
    }

    #[test]
    fn encodings() {
        assert_eq!(text("Bj\u{f6}rk.mp3".as_bytes()), "Björk.mp3");
        assert_eq!(text(b"Bj\xf6rk \x96 It\x92s.mp3"), "Björk – It’s.mp3");
        assert_eq!(text(b"\xff\xfeB\0\xf6\0"), "Bö");
        assert_eq!(text(b"\xfe\xff\0B\0\xf6"), "Bö");
    }

    #[test]
    fn file_addresses() {
        assert_eq!(file_url("///C:/My%20Music/100%25.mp3"), "C:/My Music/100%.mp3");
        assert_eq!(file_url("///music/me/a.mp3"), "/music/me/a.mp3");
        assert_eq!(file_url("//localhost/home/a.mp3"), "/home/a.mp3");
        assert_eq!(file_url("//nas/music/a.mp3"), "//nas/music/a.mp3");
    }

    #[test]
    fn empty() {
        assert_eq!(List::default().problem().unwrap(), "the playlist file names no music");
    }
}
