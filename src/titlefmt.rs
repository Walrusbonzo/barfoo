//! A subset of foobar2000's title formatting, for naming converted and moved files.
//!
//! `%field%` is a tag (missing: "?"), `[...]` is dropped when a field inside it is missing,
//! `'...'` is literal text (`''` is a quote), and `$func(a,b,...)` calls one of the functions
//! below. A '/' in the result separates folders.

use std::collections::BTreeMap;

/// Tag values by lower-case foobar2000 field name (`artist`, `album artist`, `tracknumber`, ...).
pub type Fields = BTreeMap<String, String>;

/// Evaluate `pattern`. Field values have '/' replaced so they cannot create folders.
pub fn format(pattern: &str, fields: &Fields) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut p = Parser { s: &chars, i: 0, fields };
    p.seq(&[]).0
}

struct Parser<'a> {
    s: &'a [char],
    i: usize,
    fields: &'a Fields,
}

impl Parser<'_> {
    /// Evaluate until one of `stop` (not consumed) or the end. Returns (text, any field found,
    /// any field missing).
    fn seq(&mut self, stop: &[char]) -> (String, bool, bool) {
        let (mut out, mut found, mut missing) = (String::new(), false, false);
        while let Some(&c) = self.s.get(self.i) {
            if stop.contains(&c) {
                break;
            }
            self.i += 1;
            match c {
                '%' => {
                    let name = self.until('%');
                    match self.field(&name.to_lowercase()) {
                        Some(v) => {
                            out.push_str(&v);
                            found = true;
                        }
                        None => {
                            out.push('?');
                            missing = true;
                        }
                    }
                }
                '[' => {
                    let (t, f, m) = self.seq(&[']']);
                    self.i += 1;
                    if !m {
                        out.push_str(&t);
                    }
                    found |= f && !m;
                }
                '\'' => {
                    if self.s.get(self.i) == Some(&'\'') {
                        out.push('\'');
                        self.i += 1;
                    } else {
                        out.push_str(&self.until('\''));
                    }
                }
                '$' => {
                    let name = self.ident();
                    if self.s.get(self.i) != Some(&'(') {
                        out.push('$');
                        out.push_str(&name);
                        continue;
                    }
                    self.i += 1;
                    let mut args = Vec::new();
                    loop {
                        let a = self.seq(&[',', ')']);
                        args.push(a);
                        match self.s.get(self.i) {
                            Some(',') => self.i += 1,
                            _ => {
                                self.i += 1;
                                break;
                            }
                        }
                    }
                    let (t, f) = call(&name.to_lowercase(), &args);
                    out.push_str(&t);
                    found |= f;
                }
                _ => out.push(c),
            }
        }
        (out, found, missing)
    }

    fn until(&mut self, end: char) -> String {
        let mut s = String::new();
        while let Some(&c) = self.s.get(self.i) {
            self.i += 1;
            if c == end {
                break;
            }
            s.push(c);
        }
        s
    }

    fn ident(&mut self) -> String {
        let mut s = String::new();
        while let Some(&c) = self.s.get(self.i) {
            if !(c.is_alphanumeric() || c == '_') {
                break;
            }
            s.push(c);
            self.i += 1;
        }
        s
    }

    fn field(&self, name: &str) -> Option<String> {
        let get = |k: &str| self.fields.get(k).filter(|v| !v.is_empty()).cloned();
        let v = match name {
            "artist" => get("artist").or_else(|| get("album artist")).or_else(|| get("composer")).or_else(|| get("performer")),
            "album artist" => get("album artist").or_else(|| get("artist")).or_else(|| get("composer")),
            "track artist" => {
                let (a, aa) = (get("artist"), get("album artist"));
                if a.is_some() && aa.is_some() && a != aa { a } else { None }
            }
            "title" => get("title").or_else(|| get("filename")),
            "tracknumber" => get("tracknumber").map(|t| {
                let n = t.split('/').next().unwrap_or("").trim().to_string();
                if n.len() == 1 { format!("0{n}") } else { n }
            }),
            "discnumber" => get("discnumber").map(|d| d.split('/').next().unwrap_or("").trim().to_string()),
            _ => get(name),
        }?;
        Some(v.replace('/', "-"))
    }
}

fn call(name: &str, args: &[(String, bool, bool)]) -> (String, bool) {
    let arg = |n: usize| args.get(n).map(|a| a.0.clone()).unwrap_or_default();
    let truth = |n: usize| args.get(n).is_some_and(|a| a.1);
    let num = |n: usize| arg(n).trim().parse::<i64>().unwrap_or(0);
    // A width for format!, cut to u16::MAX: format! panics on a larger one.
    let width = |n: usize| num(n).clamp(0, u16::MAX as i64) as usize;
    let text = match name {
        "num" => {
            let digits: String = arg(0).chars().take_while(|c| c.is_ascii_digit()).collect();
            format!("{:0width$}", digits.parse::<i64>().unwrap_or(0), width = width(1))
        }
        "if" => if truth(0) { arg(1) } else { arg(2) },
        "if2" => if truth(0) { arg(0) } else { arg(1) },
        "if3" => args.iter().find(|a| a.1).or(args.last()).map(|a| a.0.clone()).unwrap_or_default(),
        "ifgreater" => if num(0) > num(1) { arg(2) } else { arg(3) },
        "ifequal" => if num(0) == num(1) { arg(2) } else { arg(3) },
        "strcmp" => return (String::new(), arg(0) == arg(1)),
        "stricmp" => return (String::new(), arg(0).to_lowercase() == arg(1).to_lowercase()),
        "left" | "cut" => arg(0).chars().take(num(1).max(0) as usize).collect(),
        "right" => {
            let s: Vec<char> = arg(0).chars().collect();
            s[s.len().saturating_sub(num(1).max(0) as usize)..].iter().collect()
        }
        "pad" => format!("{:<width$}", arg(0), width = width(1)),
        "trim" => arg(0).trim().to_string(),
        "lower" => arg(0).to_lowercase(),
        "upper" => arg(0).to_uppercase(),
        "caps" => arg(0)
            .split(' ')
            .map(|w| {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().chain(c.flat_map(char::to_lowercase)).collect()).unwrap_or_default()
            })
            .collect::<Vec<String>>()
            .join(" "),
        "replace" => {
            let mut s = arg(0);
            for pair in args[1..].chunks(2) {
                if pair.len() == 2 && !pair[0].0.is_empty() {
                    s = s.replace(&pair[0].0, &pair[1].0);
                }
            }
            s
        }
        "year" => arg(0).chars().take(4).collect(),
        "len" => arg(0).chars().count().to_string(),
        _ => format!("[unknown function {name}]"),
    };
    let found = args.iter().any(|a| a.1);
    (text, found)
}

/// Make a formatted name safe as a relative path: no empty, "." or ".." parts, no NUL, and
/// no part longer than the file system allows. On Windows, also none of the characters it
/// doesn't allow in names.
pub fn sanitize(path: &str) -> String {
    path.split('/')
        .map(|p| {
            let p = p.replace('\0', "");
            let p = if cfg!(windows) { p.replace(['<', '>', ':', '"', '\\', '|', '?', '*'], "-") } else { p };
            let p = p.trim();
            let mut cut = p.len().min(200);
            while !p.is_char_boundary(cut) {
                cut -= 1;
            }
            // Trailing dots go before the check: a part of dots only (".", "..", "...") is then
            // empty.
            let p = p[..cut].trim_end_matches('.');
            if p.is_empty() { "_".to_string() } else { p.to_string() }
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let mut f = Fields::new();
        f.insert("artist".into(), "AC/DC".into());
        f.insert("album".into(), "Back in Black".into());
        f.insert("tracknumber".into(), "3/10".into());
        f.insert("title".into(), "Hells Bells".into());
        assert_eq!(format("%artist%/%album%/%tracknumber%. %title%", &f), "AC-DC/Back in Black/03. Hells Bells");
        assert_eq!(format("[%discnumber%.]%tracknumber%", &f), "03");
        assert_eq!(format("%album%[ '('%date%')']", &f), "Back in Black");
        f.insert("date".into(), "1980-07-25".into());
        assert_eq!(format("%album%[ '('$year(%date%)')']", &f), "Back in Black (1980)");
        assert_eq!(format("$num(%tracknumber%,3) $upper(%title%)", &f), "003 HELLS BELLS");
        assert_eq!(format("$if(%genre%,yes,no) %genre%", &f), "no ?");
        assert_eq!(format("it''s $if2(%genre%,%album%)", &f), "it's Back in Black");
        assert_eq!(sanitize(" a/../b./"), "a/_/b/_");
        let odd = if cfg!(windows) { "A- B-/C-D" } else { "A: B?/C\\D" };
        assert_eq!(sanitize("A: B?/C\\D"), odd);
    }

    #[test]
    fn dots_only_parts() {
        assert_eq!(sanitize("..."), "_");
        assert_eq!(sanitize("Band/..../ . /."), "Band/_/_/_");
        assert_eq!(sanitize(&".".repeat(300)), "_");
        // An album and a title of dots, named as the converter and the file mover name files.
        let f = Fields::from([("album".to_string(), "...".to_string()), ("title".to_string(), "...".to_string())]);
        assert_eq!(sanitize(&format("%album%/%title%", &f)), "_/_");
        assert_eq!(sanitize("...And Justice/Vol. 2..."), "...And Justice/Vol. 2");
    }

    #[test]
    fn widths_beyond_format() {
        // A width above u16::MAX, which format! refuses with a panic, counts as u16::MAX.
        let f = Fields::from([("title".to_string(), "Hells Bells".to_string()), ("tracknumber".to_string(), "3".to_string())]);
        assert_eq!(format("$pad(%title%,70000)", &f).len(), 65535);
        assert_eq!(format("$num(%title%,70000)", &f).len(), 65535);
        assert_eq!(format("$num(%tracknumber%,9223372036854775807)", &f).len(), 65535);
        // As the converter and the file mover name files.
        assert_eq!(sanitize(&format("%tracknumber%. $pad(%title%,70000)", &f)), "03. Hells Bells");
        // Other widths are used as given.
        assert_eq!(format("$pad(%title%,13)|$num(%tracknumber%,4)|$pad(x,-5)|$num(7,-1)", &f), "Hells Bells  |0003|x|7");
        assert_eq!(format("$pad(x,65535)", &f).len(), 65535);
    }
}
