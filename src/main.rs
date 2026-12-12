mod config;
mod cue;
mod db;
mod decode;
mod dlna;
mod dsdpad;
mod dst;
mod dvda;
mod engine;
mod httpd;
mod output;
mod remote;
mod sacd;
mod scan;
mod spdif;
mod track;
#[cfg(feature = "gui")]
mod ui;

use engine::{Cmd, Event, Player};
use md5::{Digest, Md5};
use std::path::PathBuf;
use std::sync::Arc;

fn usage() {
    eprintln!(
        "barfoo                      start the player\n\
         barfoo daemon               run without a window, controlled by the companion app\n\
         barfoo play <paths...>      play files/folders without the GUI\n\
         barfoo verify <paths...>    decode FLAC files and compare with their embedded MD5\n\
         barfoo decode <paths...>    decode fully and print the PCM format and MD5\n\
         barfoo probe <file>         show stream info and tags\n\
         barfoo devices              list HDMI outputs\n\
         barfoo renderer             find the DLNA renderer and show its state\n\
         (set BARFOO_OUTPUT=dlna to play through the DLNA renderer instead of HDMI)"
    );
}

fn main() {
    decode::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = || args[1..].iter().map(PathBuf::from).collect::<Vec<_>>();
    match args.first().map(String::as_str) {
        #[cfg(feature = "gui")]
        None => ui::run(),
        Some("daemon") => {
            if let Err(e) = remote::run_headless() {
                eprintln!("barfoo: {e:#}");
            }
        }
        Some("play") => play(paths()),
        Some("verify") => verify(paths()),
        Some("probe") if args.len() > 1 => match decode::probe(&args[1]) {
            Ok(t) => println!("{t:#?}"),
            Err(e) => eprintln!("{e:#}"),
        },
        Some("decode") => {
            let tracks = scan::expand(&paths()).iter().filter_map(|f| decode::probe(f).ok()).flatten().collect::<Vec<_>>();
            for tr in tracks {
                let (f, t) = (format!("{} #{} {}", tr.path, tr.subtrack, tr.title), std::time::Instant::now());
                match pcm_md5(&tr) {
                    Ok((md5, fmt)) => {
                        let hex: String = md5.iter().map(|b| format!("{b:02x}")).collect();
                        println!("{hex} {} Hz {} bit {} ch {:?} {:.1}s  {f}", fmt.rate, fmt.bits, fmt.channels, fmt.chmap, t.elapsed().as_secs_f32());
                    }
                    Err(e) => println!("ERROR {f}: {e:#}"),
                }
            }
        }
        // dump <out.raw> <path> <subtrack> [seek secs] [max secs]: raw interleaved s32le for testing
        Some("dump") if args.len() > 3 => {
            use std::io::Write;
            let mut dec = decode::Decoder::open(&args[2], args[3].parse().unwrap_or(0)).expect("open");
            if let Some(s) = args.get(4).and_then(|s| s.parse::<f64>().ok()) {
                dec.seek(s).expect("seek");
            }
            let max = args.get(5).and_then(|s| s.parse::<f64>().ok()).unwrap_or(f64::MAX);
            let mut out = std::io::BufWriter::new(std::fs::File::create(&args[1]).expect("create"));
            let (mut frames, mut first) = (0u64, None);
            while let Some(c) = dec.next().expect("decode") {
                first.get_or_insert(c.pos);
                frames += (c.data.len() / dec.fmt.channels as usize) as u64;
                for v in &c.data {
                    out.write_all(&v.to_le_bytes()).unwrap();
                }
                if frames as f64 / dec.fmt.rate as f64 >= max {
                    break;
                }
            }
            println!("{:?} frames={frames} first_pos={:?}", dec.fmt, first);
        }
        // spdif <out.raw> <file>: write the IEC 61937 bitstream barfoo would send
        Some("spdif") if args.len() > 2 => {
            use std::io::Write;
            let all = ["ac3", "eac3", "dts", "dtshd", "truehd"].map(String::from);
            match spdif::Spdif::try_open(&args[2], &all) {
                Ok(Some(mut s)) => {
                    let mut out = std::io::BufWriter::new(std::fs::File::create(&args[1]).expect("create"));
                    let mut total = 0usize;
                    while let Some(b) = s.next_bytes().expect("read") {
                        total += b.len();
                        out.write_all(&b).unwrap();
                    }
                    let secs = total as f64 / (2.0 * s.fmt.channels as f64 * s.fmt.rate as f64);
                    println!("{} carrier {} Hz {} ch, {total} bytes = {secs:.2} s", s.codec, s.fmt.rate, s.fmt.channels);
                }
                Ok(None) => println!("not a passthrough format"),
                Err(e) => eprintln!("{e:#}"),
            }
        }
        Some("sacd") if args.len() > 1 => match sacd::open_disc(&args[1]) {
            Ok(d) => {
                println!("{} / {} / {}", d.artist, d.album, d.year);
                for (name, area) in [("stereo", &d.stereo), ("multi", &d.multi)] {
                    let Some(a) = area else { continue };
                    println!("{name}: {} ch dst={} rate={} lsn {}..{}", a.channels, a.dst, a.dsd_rate, a.first_lsn, a.last_lsn);
                    for (i, t) in a.tracks.iter().enumerate() {
                        let mut r = sacd::FrameReader::new(&args[1], a, t.start_lsn).unwrap();
                        let f: Vec<String> = (0..3).filter_map(|_| r.next().ok().flatten()).map(|f| format!("{}:{}", f.time, f.data.len())).collect();
                        println!("  {:2} start={} frames={} lsn={}+{} first={:?} {} - {}", i + 1, t.start, t.frames, t.start_lsn, t.length_lsn, f, t.performer, t.title);
                    }
                }
            }
            Err(e) => eprintln!("{e:#}"),
        },
        // serve <paths...>: publish tracks on the media server and print their URLs (testing)
        Some("serve") => {
            let server = httpd::Server::start(config::DLNA_PORT).expect("start server");
            for f in scan::expand(&paths()).iter().filter_map(|f| decode::probe(f).ok()).flatten() {
                let p = server.publish(&Arc::new(f));
                println!("http://127.0.0.1:{}{} {} | {}", server.port, p.path, p.mime, p.how);
            }
            std::thread::sleep(std::time::Duration::from_secs(
                std::env::var("BARFOO_SERVE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(3600),
            ));
        }
        Some("renderer") => match dlna::discover(config::DLNA_RENDERER) {
            Ok(r) if args.get(1).is_some_and(|a| a == "stop") => println!("stop: {:?}", r.stop().map_err(|e| format!("{e:#}"))),
            Ok(r) => println!(
                "{} | state {} | position {:.0}s | this PC is {}",
                r.name,
                r.state().unwrap_or_else(|e| format!("{e:#}")),
                r.position().map(|p| p.secs).unwrap_or(0.0),
                r.local_ip
            ),
            Err(e) => eprintln!("{e:#}"),
        },
        Some("devices") => {
            for p in output::hdmi_ports() {
                let state = if p.connected {
                    let bitstream = if p.codecs.is_empty() { "PCM only".to_string() } else { p.codecs.join(" ") };
                    format!("{} ({} ch, {})", p.monitor, p.channels, bitstream)
                } else {
                    "not connected".into()
                };
                println!("{}  {}", p.device, state);
            }
            println!("selected: {}", config::device());
        }
        _ => usage(),
    }
}

fn play(paths: Vec<PathBuf>) {
    let player = Player::new(config::device(), config::BUFFER_MS);
    let tracks: Vec<_> = scan::expand(&paths)
        .iter()
        .filter_map(|f| decode::probe(f).ok())
        .flatten()
        .map(Arc::new)
        .collect();
    *player.queue.lock().unwrap() = tracks;
    player.send(Cmd::Play(0));
    for ev in player.events.iter() {
        match ev {
            Event::TrackStarted(i, info) => {
                let t = player.queue.lock().unwrap()[i].clone();
                println!("\n{} - {}\n  {}", t.artist, t.display_title(), info);
            }
            Event::Error(e) => eprintln!("error: {e}"),
            Event::Stopped => break,
            Event::Position(p) => {
                use std::io::Write;
                print!("\r  {}  ", track::fmt_time(p));
                let _ = std::io::stdout().flush();
            }
            _ => {}
        }
    }
}

/// MD5 of the decoded PCM, laid out the way FLAC defines its STREAMINFO signature.
fn pcm_md5(track: &track::Track) -> anyhow::Result<([u8; 16], decode::PcmFormat)> {
    let mut dec =
        decode::Decoder::open_opts(&track.path, track.subtrack, None, std::env::var("BARFOO_UNWRAP_DTS").is_ok())?;
    dec.set_range(track.start, track.end)?;
    let fmt = dec.fmt.clone();
    let bytes = (fmt.bits / 8) as usize;
    let shift = 32 - fmt.bits as u32;
    let mut h = Md5::new();
    let mut buf = Vec::new();
    while let Some(chunk) = dec.next()? {
        buf.clear();
        for s in &chunk.data {
            buf.extend_from_slice(&(s >> shift).to_le_bytes()[..bytes]);
        }
        h.update(&buf);
    }
    Ok((h.finalize().into(), fmt))
}

/// (stored MD5, bits per sample) from the STREAMINFO block.
fn flac_streaminfo(path: &str) -> Option<([u8; 16], u8)> {
    use std::io::Read;
    let mut head = [0u8; 42];
    std::fs::File::open(path).ok()?.read_exact(&mut head).ok()?;
    if &head[..4] != b"fLaC" || head[4] & 0x7f != 0 {
        return None;
    }
    let bits = (((head[20] & 1) << 4) | (head[21] >> 4)) + 1;
    Some((head[26..42].try_into().ok()?, bits))
}

fn verify(paths: Vec<PathBuf>) {
    let (mut ok, mut bad, mut skipped) = (0, 0, 0);
    for f in scan::expand(&paths) {
        let Some((stored, bits)) = flac_streaminfo(&f) else {
            skipped += 1;
            continue;
        };
        if stored == [0u8; 16] || bits % 8 != 0 {
            skipped += 1;
            continue;
        }
        match pcm_md5(&track::Track { path: f.clone(), ..Default::default() }) {
            Ok((got, fmt)) if got == stored => {
                ok += 1;
                println!("OK    {} Hz {} bit {} ch  {f}", fmt.rate, fmt.bits, fmt.channels);
            }
            Ok((_, fmt)) => {
                bad += 1;
                println!("FAIL  {} Hz {} bit {} ch  {f}", fmt.rate, fmt.bits, fmt.channels);
            }
            Err(e) => {
                bad += 1;
                println!("ERROR {f}: {e:#}");
            }
        }
    }
    println!("\n{ok} bit-perfect, {bad} failed, {skipped} skipped (not FLAC, no stored MD5, or odd bit depth)");
}
