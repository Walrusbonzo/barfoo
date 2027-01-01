#![cfg_attr(target_arch = "arm", feature(stdarch_arm_neon_intrinsics))]
// A program with a window: Windows would open a console for it otherwise.
#![cfg_attr(all(windows, feature = "gui", not(test)), windows_subsystem = "windows")]
// Some parts are only there for the vector code of other CPUs.
#![cfg_attr(target_arch = "arm", allow(dead_code))]
// And some variables only change where x86-64's vectors have done the first part.
#![cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]

mod ahead;
mod alac;
mod ape;
mod atmos;
mod art;
mod avcodec;
mod bdsrc;
mod bench;
mod bluray;
mod columns;
mod config;
#[cfg(all(windows, feature = "gui"))]
mod console;
mod speakers;
mod convert;
mod crc;
mod crashlog;
mod crew;
mod cue;
mod db;
mod decode;
mod demux;
mod dlna;
mod dsdbytes;
mod dsdfile;
mod dsdpad;
mod dsdpcm;
mod dsdsrc;
mod dst;
mod dts;
mod dtssrc;
mod dvd;
mod dvda;
mod dvdv;
mod engine;
mod errlog;
mod filecache;
mod fit;
mod flac;
mod flacsrc;
mod fpl;
mod isoformat;
mod m3u;
mod readers;
mod xmllist;
mod lossy;
mod made;
mod metabase;
mod mlp;
mod mlpsrc;
mod mp3fix;
mod mux;
mod original;
#[cfg(target_os = "android")]
mod nfs;
#[cfg(feature = "gui")]
mod discogs;
#[cfg(feature = "gui")]
mod musicbrainz;
#[cfg(feature = "gui")]
mod xmltags;
mod fileops;
mod formattest;
mod httpd;
#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
#[cfg_attr(test, allow(dead_code))]
mod applink;
#[cfg_attr(windows, path = "output_windows.rs")]
#[cfg_attr(target_os = "android", path = "output_android.rs")]
#[cfg_attr(target_os = "macos", path = "output_mac.rs")]
// The tests of the engine have a device of their own.
#[cfg_attr(test, allow(dead_code))]
mod output;
mod pcm;
mod profile;
mod quantise;
mod rg;
mod remote;
mod sacd;
mod scan;
#[cfg(target_os = "android")]
mod smb;
mod sort;
mod soxr;
mod spdif;
mod spread;
mod tags;
mod tak;
#[cfg(test)]
mod testing;
mod titlefmt;
mod track;
mod tta;
mod vectors;
mod vfs;
mod wavpack;
mod wmal;
#[cfg(any(target_os = "linux", test))]
mod written;
#[cfg(feature = "gui")]
mod ui;

use engine::{Cmd, Event, Player};
use std::path::PathBuf;
use std::sync::Arc;

fn usage() {
    eprintln!(
        "barfoo [paths...]           start the player, adding files/folders to the playlist\n\
         barfoo daemon               run without a window, controlled by the companion app\n\
         barfoo play <paths...>      play files/folders without the GUI\n\
         barfoo verify <paths...>    decode FLAC, WavPack and TAK files and compare with their stored MD5\n\
         barfoo bench [names...]     time the codecs on this processor (--seconds n for each, --core n,\n\
         \x20                           --plain: the portable code too; barfoo bench wavpack: only those)\n\
         barfoo decode <paths...>    decode fully and print the PCM format and MD5\n\
         barfoo probe <file>         show stream info and tags\n\
         barfoo isoformats           find the formats of every disc image in the playlists\n\
         barfoo devices              list the outputs (HDMI; on Windows and macOS, all of them)\n\
         barfoo renderer             find the DLNA renderer and show its state\n\
         barfoo profile              play your music's formats on the DLNA renderer to learn what it supports\n\
         \x20                           (profile auto: without asking what you hear; again: from scratch;\n\
         \x20                            quick: leave out what follows from a better version playing)\n\
         barfoo profile show         what the renderer was found to play\n\
         barfoo profile formats      the formats in your music\n\
         (BARFOO_OUTPUT=hdmi or dlna chooses another output for play than the system's; the daemon's\n\
         \x20usual one is dlna)"
    );
}

fn main() {
    // A command, not files to open.
    #[cfg(all(windows, feature = "gui"))]
    if std::env::args_os().nth(1).is_some_and(|a| !std::path::Path::new(&a).exists()) {
        console::attach();
    }
    crashlog::start();
    decode::init();
    isoformat::load();
    // (A name that isn't valid Unicode must not end the program.)
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let paths = || args[1..].iter().map(PathBuf::from).collect::<Vec<_>>();
    match args.first().map(String::as_str) {
        #[cfg(feature = "gui")]
        None => ui::run(&[]),
        // convert <flac|wv|mp3|m4a> <quality> <bits|-> <rate|-> <layout index|-> <folder> <paths...>
        Some("convert") if args.len() > 7 => {
            // "original": the source's own compressed audio in Matroska.
            let codec = match args[1].as_str() {
                "original" => convert::Codec::Original,
                ext => convert::CODECS.iter().find(|(c, _)| c.ext() == ext).expect("codec").0,
            };
            let opt = |s: &str| (s != "-").then(|| s.parse::<u32>().expect("number"));
            let settings = convert::Settings {
                precision: 28,
                codec,
                quality: args[2].parse().unwrap(),
                // BARFOO_HYBRID=<kbps>, with a c after it for a correction file too.
                hybrid: std::env::var("BARFOO_HYBRID").ok().map(|h| convert::Hybrid {
                    kbps: h.trim_end_matches('c').parse().expect("kbps"),
                    correction: h.ends_with('c'),
                }),
                bits: opt(&args[3]).map(|b| b as u8),
                rate: opt(&args[4]),
                layout: opt(&args[5]).map(|l| l as usize),
                foobar_downmix: std::env::var("BARFOO_FOOBAR_DOWNMIX").is_ok(),
                folder: Some(PathBuf::from(&args[6])),
                pattern: convert::DEFAULT_PATTERN.into(),
                overwrite: true,
                // BARFOO_INPUT_GAIN=track|album, BARFOO_SCAN_OUTPUT=tracks|albums.
                input_gain: match std::env::var("BARFOO_INPUT_GAIN").as_deref() {
                    Ok("track") => convert::InputGain::Track,
                    Ok("album") => convert::InputGain::Album,
                    _ => convert::InputGain::Off,
                },
                prevent_clipping: std::env::var("BARFOO_GAIN_CLIP").is_err(),
                // BARFOO_CONVERT_THREADS=<n>; else as many as turn out to be fastest.
                threads: std::env::var("BARFOO_CONVERT_THREADS").ok().map(|n| n.parse().expect("threads")),
                scan_output: match std::env::var("BARFOO_SCAN_OUTPUT").as_deref() {
                    Ok("tracks") => convert::OutputScan::Tracks,
                    Ok("albums") => convert::OutputScan::Albums,
                    _ => convert::OutputScan::Off,
                },
            };
            let tracks = tracks(&args[7..].iter().map(PathBuf::from).collect::<Vec<_>>());
            let rx = convert::spawn(tracks.clone(), settings, Default::default());
            while let Ok(p) = rx.recv() {
                match p {
                    convert::Progress::Done(i, r) => println!("{} -> {r:?}", tracks[i].path),
                    convert::Progress::Finished => break,
                    convert::Progress::Scanned(i, r) => println!("{} scan: {r:?}", tracks[i].path),
                    convert::Progress::Threads(n, Some(note)) => println!("{note} ({n} threads)"),
                    convert::Progress::At(..) | convert::Progress::Threads(..) | convert::Progress::Left(_) | convert::Progress::Scanning(_) => {}
                }
            }
        }
        // tag <file> [field=value ...]: write fields (empty value removes), then show the tags
        Some("tag") if args.len() > 1 => {
            let cur = tags::read(&args[1]).unwrap_or_default();
            let changes: titlefmt::Fields = args[2..].iter().filter_map(|a| a.split_once('=')).map(|(k, v)| (k.to_lowercase(), v.to_string())).collect();
            if let Err(e) = tags::write(&args[1], &cur, &changes) {
                eprintln!("{e:#}");
            }
            for (k, v) in tags::read(&args[1]).unwrap_or_default() {
                println!("{k} = {v}");
            }
        }
        // rg <paths...>: ReplayGain scan, tracks and the whole set as one album
        Some("rg") if args.len() > 1 => {
            let tracks = tracks(&paths());
            let mut all = Vec::new();
            for t in &tracks {
                match rg::measure(t, &Default::default(), &|_| {}) {
                    Ok(m) => {
                        println!("{} {}  {}", rg::gain(&m.blocks).map(rg::fmt_gain).unwrap_or("-".into()), rg::fmt_peak(m.peak), t.path);
                        all.extend(m.blocks);
                    }
                    Err(e) => println!("ERROR {}: {e:#}", t.path),
                }
            }
            println!("album {}", rg::gain(&all).map(rg::fmt_gain).unwrap_or("-".into()));
        }
        // util <optimize|minimize|rewrite|remove|sanitize|unpicture> <file>: the Utilities menu
        Some("util") if args.len() > 2 => {
            let p = &args[2];
            let r = match args[1].as_str() {
                "optimize" => tags::optimize(p, false),
                "minimize" => tags::optimize(p, true),
                "rewrite" => tags::rewrite(p),
                "remove" => tags::remove_all(p),
                "unpicture" => tags::clear_pictures(p),
                "sanitize" => tags::sanitize(p, &tags::Sanitize {
                    retain: tags::SANITIZE_RETAIN.split(',').map(String::from).collect(),
                    keep_replaygain: true,
                    year_only: true,
                    drop_single_disc: true,
                    pictures: tags::Pictures::MoveToFolder,
                }).map(|_| ()),
                o => Err(anyhow::anyhow!("unknown utility {o}")),
            };
            if let Err(e) = r {
                eprintln!("{e:#}");
            }
        }
        // disctag <image.iso|file|cue> <subtrack> [field=value ...]: a track's metabase tags
        Some("disctag") if args.len() > 2 => {
            let sub: u32 = args[2].parse().unwrap_or(1);
            // The track as a playlist has it (a file's tags seed its first XML entry).
            let probed = if args[1].to_lowercase().ends_with(".cue") { cue::tracks(&args[1]) } else { decode::probe(&args[1]) };
            let t = probed.ok().and_then(|v| v.into_iter().find(|t| t.subtrack == sub)).unwrap_or(track::Track {
                path: args[1].clone(),
                subtrack: sub,
                ..Default::default()
            });
            let changes: titlefmt::Fields = args[3..].iter().filter_map(|a| a.split_once('=')).map(|(k, v)| (k.to_lowercase(), v.to_string())).collect();
            if let Err(e) = tags::read_t(&t).and_then(|current| tags::write_t(&t, &current, &changes)) {
                eprintln!("{e:#}");
            }
            match tags::read_t(&t) {
                Ok(f) => f.iter().for_each(|(k, v)| println!("{k} = {v}")),
                Err(e) => eprintln!("{e:#}"),
            }
        }
        // art <folder>: the folder's picture as barfoo finds it (decode, then cached)
        #[cfg(feature = "gui")]
        Some("art") if args.len() > 1 => {
            let db = rusqlite::Connection::open_in_memory().unwrap();
            db.execute_batch("CREATE TABLE art(path TEXT PRIMARY KEY, mtime INTEGER NOT NULL, data BLOB NOT NULL);").unwrap();
            println!("images: {:?}", art::images(&args[1]));
            for pass in ["first (decode)", "second (cache)"] {
                let t = std::time::Instant::now();
                let r = art::load(&db, &args[1], None);
                println!("{pass}: {:?} bytes in {:.0} ms", r.map(|o| o.map(|b| b.len())), t.elapsed().as_secs_f64() * 1000.0);
            }
        }
        Some("daemon") => {
            if let Err(e) = remote::run_headless() {
                eprintln!("barfoo: {e:#}");
            }
        }
        Some("play") => play(paths()),
        Some("verify") => {
            verify(paths());
        }
        // bench [names...] [--seconds n] [--core n] [--plain]: how fast every codec is here
        Some("bench") => {
            if let Err(e) = bench::run(&args[1..]) {
                eprintln!("barfoo: {e:#}");
                std::process::exit(1);
            }
        }
        // Every version of every disc image in the playlists, so ISO Track Loading can offer
        // their formats; prints how many disc versions come in each.
        Some("isoformats") => {
            let paths = isoformat::library_discs();
            eprintln!("{} disc images", paths.len());
            let (done, failed) = isoformat::scan(&paths, &|n| {
                if n % 250 == 0 {
                    eprintln!("  {n} read");
                }
            });
            eprintln!("{done} read, {failed} could not be read");
            for (label, n) in isoformat::counts() {
                println!("{n:>6}  {label}");
            }
        }
        // crash [null]: to test the crash log
        Some("crash") => match args.get(1) {
            Some(_) => unsafe { std::ptr::null_mut::<u8>().write_volatile(1) },
            None => unsafe { libc::abort() },
        },
        Some("probe") if args.len() > 1 => match decode::probe(&args[1]) {
            Ok(t) => println!("{t:#?}"),
            Err(e) => eprintln!("{e:#}"),
        },
        Some("decode") => {
            for tr in tracks(&paths()) {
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
        // spdif <out.raw> <file> [Blu-ray subtrack] [seconds]: write the IEC 61937 bitstream barfoo would send
        Some("spdif") if args.len() > 2 => {
            use std::io::Write;
            let all = ["ac3", "eac3", "dts", "dtshd", "truehd"].map(String::from);
            let max = args.get(4).and_then(|s| s.parse::<f64>().ok()).unwrap_or(f64::MAX);
            let opened = match args.get(3).and_then(|s| s.parse().ok()) {
                Some(subtrack) => spdif::Spdif::try_open_bluray(&args[2], subtrack, &all),
                None => spdif::Spdif::try_open(&args[2], &all),
            };
            match opened {
                Ok(spdif::Tried::Yes(mut s)) => {
                    let mut out = std::io::BufWriter::new(std::fs::File::create(&args[1]).expect("create"));
                    let mut total = 0usize;
                    while let Some(b) = s.next_bytes().expect("read") {
                        total += b.len();
                        out.write_all(&b).unwrap();
                        if total as f64 / (2.0 * s.fmt.channels as f64 * s.fmt.rate as f64) >= max {
                            break;
                        }
                    }
                    let secs = total as f64 / (2.0 * s.fmt.channels as f64 * s.fmt.rate as f64);
                    println!("{} carrier {} Hz {} ch, {total} bytes = {secs:.2} s", s.codec, s.fmt.rate, s.fmt.channels);
                }
                Ok(spdif::Tried::No(_)) => println!("not a passthrough format"),
                Err(e) => eprintln!("{e:#}"),
            }
        }
        // bluray <image.iso|BDMV/index.bdmv>: the playlists, chapters and audio streams barfoo uses
        Some("bluray") if args.len() > 1 => match bluray::open_disc(&args[1]) {
            Ok(d) => {
                println!("name: {:?}", d.name);
                for t in &d.titles {
                    let clips: Vec<&str> = t.clips.iter().map(|c| c.id.as_str()).collect();
                    println!("playlist {:05}: {:.0} s, clips {clips:?}, {} songs", t.playlist, t.duration, t.songs().len());
                    for a in &t.audio {
                        println!("  audio pid {:#x} coding {:#x} {} {}", a.pid, a.coding, a.lang, if a.lossless() { "lossless" } else { "" });
                    }
                    for (i, (s, l)) in t.songs().iter().enumerate() {
                        println!("  {:2}. {:8.2} +{:7.2}", i + 1, s, l);
                    }
                }
            }
            Err(e) => eprintln!("{e:#}"),
        },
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
        // dstbench <sacd.iso> [frames] [stereo|multi]: time barfoo's DST decoder on frames held in memory
        Some("dstbench") if args.len() > 1 => match sacd::open_disc(&args[1]) {
            Ok(d) => {
                let want: usize = args.get(2).and_then(|n| n.parse().ok()).unwrap_or(1500);
                println!("decoder build: {}", dst::DstDecoder::tier());
                for (name, area) in [("stereo", &d.stereo), ("multi", &d.multi)] {
                    let Some(a) = area.as_ref().filter(|a| a.dst) else { continue };
                    if args.get(3).is_some_and(|only| only != name) {
                        continue;
                    }
                    let t = &a.tracks[a.tracks.len() / 2];
                    let mut r = sacd::FrameReader::new(&args[1], a, t.start_lsn + t.length_lsn / 3).unwrap();
                    let frames: Vec<_> = (0..want).map_while(|_| r.next().ok().flatten()).collect();
                    let ch = a.channels as usize;
                    let mut dst = dst::DstDecoder::new(ch, (a.dsd_rate / 8 / 75) as usize);
                    let mut out = vec![0u8; dst.frame_bytes()];
                    let (mut best, mut bad, mut plain) = (f64::MAX, 0, 0);
                    // Several at once, as playback and conversion do it.
                    let mut together = dst::DstFrames::new(ch, (a.dsd_rate / 8 / 75) as usize);
                    let packed_frames: Vec<&[u8]> = frames.iter().map(|f| &f.data[..]).collect();
                    let mut best_together = f64::MAX;
                    let mut sum = <md5::Md5 as md5::Digest>::new();
                    let mut tables = [0usize; 17];
                    for pass in 0..5 {
                        let t0 = std::time::Instant::now();
                        for f in &frames {
                            let ok = dst.decode(&f.data, &mut out).is_ok();
                            if pass == 0 {
                                md5::Digest::update(&mut sum, &out);
                                bad += !ok as usize;
                                plain += dst.last_orders().is_empty() as usize;
                                for o in dst.last_orders() {
                                    tables[o.div_ceil(8)] += 1;
                                }
                            }
                        }
                        best = best.min(t0.elapsed().as_secs_f64());
                    }
                    for pass in 0..5 {
                        let (mut sum_together, mut seconds) = (<md5::Md5 as md5::Digest>::new(), 0.0);
                        for some in packed_frames.chunks(together.at_once()) {
                            let t0 = std::time::Instant::now();
                            let unpacked = together.decode(some);
                            seconds += t0.elapsed().as_secs_f64();
                            for frame in unpacked.iter().flatten().filter(|_| pass == 0) {
                                md5::Digest::update(&mut sum_together, frame);
                            }
                        }
                        best_together = best_together.min(seconds);
                        if pass == 0 && bad == 0 && md5::Digest::finalize(sum_together) != md5::Digest::finalize(sum.clone()) {
                            println!("  {} at once: DIFFERENT OUTPUT", together.at_once());
                        }
                    }
                    let n = frames.len() as f64;
                    let packed: usize = frames.iter().map(|f| f.data.len()).sum();
                    println!(
                        "{name}: {ch} ch, {} frames ({:.1} s of audio), ratio {:.2}, {bad} failed, {plain} plain DSD",
                        frames.len(),
                        n / 75.0,
                        n * dst.frame_bytes() as f64 / packed as f64
                    );
                    println!(
                        "  {:.3} s  = {:.1}x real time, {:.0} frames/s, {:.1} ns per bit, {:.1} MB/s of DSD out",
                        best,
                        n / 75.0 / best,
                        n / best,
                        best * 1e9 / (n * dst.frame_bytes() as f64 * 8.0),
                        n * dst.frame_bytes() as f64 / best / 1e6
                    );
                    println!("  {} at once: {best_together:.3} s  = {:.1}x real time", together.at_once(), n / 75.0 / best_together);
                    let total: usize = tables.iter().sum();
                    let mean = tables.iter().enumerate().map(|(k, c)| k * c).sum::<usize>() as f64 / total.max(1) as f64;
                    let hist: Vec<String> = tables.iter().enumerate().filter(|(_, c)| **c > 0).map(|(k, c)| format!("{k}:{:.0}%", 100.0 * *c as f64 / total as f64)).collect();
                    println!("  lookup tables needed per filter (of 16): mean {mean:.1}  [{}]", hist.join(" "));
                    let hex: String = md5::Digest::finalize(sum).iter().map(|b| format!("{b:02x}")).collect();
                    println!("  output md5 {hex}");
                }
            }
            Err(e) => eprintln!("{e:#}"),
        },
        // serve <paths...>: publish tracks on the media server and print their URLs (testing)
        Some("serve") => {
            let server = httpd::shared().expect("start server");
            for f in tracks(&paths()) {
                let p = server.publish(&Arc::new(f));
                println!("http://127.0.0.1:{}{} {} | {}", server.port, p.path, p.mime, p.how);
            }
            std::thread::sleep(std::time::Duration::from_secs(
                std::env::var("BARFOO_SERVE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(3600),
            ));
        }
        Some("renderer") => match dlna::discover(&config::dlna_renderer()) {
            Ok(r) if args.get(1).is_some_and(|a| a == "stop") => println!("stop: {:?}", r.stop().map_err(|e| format!("{e:#}"))),
            // renderer volume <0-100>: set the amp's volume
            Ok(r) if args.get(1).is_some_and(|a| a == "volume") && args.len() > 2 => {
                println!("set: {:?}", r.set_volume(args[2].parse().unwrap_or(0)).map_err(|e| format!("{e:#}")));
                println!("volume now {:?}", r.volume().map_err(|e| format!("{e:#}")));
            }
            Ok(r) => println!(
                "{} | state {} | position {:.0}s | volume {} {}| this PC is {}",
                r.name,
                r.state().unwrap_or_else(|e| format!("{e:#}")),
                r.position().map(|p| p.secs).unwrap_or(0.0),
                r.volume().map(|v| v.to_string()).unwrap_or_else(|e| format!("({e:#})")),
                if r.muted().unwrap_or(false) { "(muted) " } else { "" },
                r.local_ip
            ),
            Err(e) => eprintln!("{e:#}"),
        },
        Some("profile") => profile_command(&args[1..]),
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
        // "Open with", or files dropped on the program: every one has to be there, or it may be a
        // mistyped command.
        #[cfg(feature = "gui")]
        Some(_) if args.iter().all(|a| std::path::Path::new(a).exists()) => {
            // In full: the barfoo already running may have been started in another folder.
            let files: Vec<PathBuf> = args.iter().map(|a| std::path::absolute(a).unwrap_or_else(|_| a.into())).collect();
            ui::run(&files)
        }
        _ => usage(),
    }
}

/// `barfoo profile`: find out what the DLNA renderer plays (see profile.rs).
fn profile_command(args: &[String]) {
    use profile::{Answer, Step};
    let has = |w: &str| args.iter().any(|a| a == w);
    if let Some(a) = args.iter().find(|a| !["auto", "again", "quick", "show", "formats"].contains(&a.as_str())) {
        eprintln!("unknown option {a}");
        return usage();
    }
    if has("formats") {
        match profile::survey(&|_| true) {
            Ok(groups) => groups.iter().for_each(|g| println!("{}", g.describe())),
            Err(e) => eprintln!("{e:#}"),
        }
        return;
    }
    if has("show") {
        match dlna::discover(&config::dlna_renderer()) {
            Ok(r) => match profile::load(&r.id) {
                Some(p) => {
                    println!("{}", p.name);
                    for (f, r) in &p.formats {
                        println!("  {:8} {}{}", r.verdict.key(), f.label(), if r.heard { "" } else { "  (not checked by ear)" });
                    }
                }
                None => println!("{} has not been tested: run barfoo profile", r.name),
            },
            Err(e) => eprintln!("{e:#}"),
        }
        return;
    }
    let ask = !has("auto");
    let options = profile::Options { device: None, ask, fresh: has("again"), quick: has("quick") };
    println!("Plays part of a track in each format on the DLNA renderer, at its current volume.");
    let (tx, steps) = std::sync::mpsc::channel();
    let (answer, answers) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || profile::run(options, tx, answers));
    let mut total = 0;
    for step in steps {
        match step {
            Step::Survey(n) => eprint!("\r{n} tracks looked at"),
            Step::Start(device, n) => {
                total = n;
                println!("\n{n} formats to try on {device}");
            }
            Step::Testing { n, label, sending, track, note } => {
                println!("\n[{n}/{total}] {label}\n  sending {sending}: {track}");
                if !note.is_empty() {
                    println!("  {note}");
                }
            }
            Step::Result(label, found) => println!("  {}: {label}", found.verdict.key()),
            Step::Ask => {
                let a = loop {
                    print!("  Heard properly? y = yes, n = silent, w = noise or wrong speakers, r = play again, a = skip ahead, s = skip this format, q = stop: ");
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    let mut line = String::new();
                    if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
                        break Answer::Stop;
                    }
                    match line.trim().to_lowercase().as_str() {
                        "y" | "yes" => break Answer::Plays,
                        "n" | "no" => break Answer::Silent,
                        "w" => break Answer::Wrong,
                        "r" => break Answer::Again,
                        "a" => break Answer::Ahead,
                        "s" => break Answer::Skip,
                        "q" => break Answer::Stop,
                        _ => {}
                    }
                };
                let _ = answer.send(a);
            }
            Step::Done(s) => println!("\n{s}"),
            Step::Failed(e) => eprintln!("\n{e}"),
        }
    }
    let _ = worker.join();
}

/// The tracks in files and folders, for the commands. It says which files can't be read, and why.
fn tracks(paths: &[PathBuf]) -> Vec<track::Track> {
    scan::wanted(paths).iter().filter_map(|w| w.probe().inspect_err(|e| eprintln!("{}: {e:#}", w.path)).ok()).flatten().collect()
}

fn play(paths: Vec<PathBuf>) {
    let player = Player::new(config::device(), config::BUFFER_MS);
    // BARFOO_REPLAYGAIN=track|album|auto applies ReplayGain (System output only).
    if let Some(g) = std::env::var("BARFOO_REPLAYGAIN").ok().and_then(|v| engine::Gain::from_key(&v)) {
        player.send(Cmd::ReplayGain(g));
    }
    player.play(tracks(&paths).into_iter().map(Arc::new).collect(), 0);
    for ev in player.events.iter() {
        match ev {
            Event::TrackStarted(t, info) => {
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

/// Where the samples to hash come from.
enum Samples {
    Pcm(Box<decode::Decoder>),
    /// Raw float or DSD in WavPack. `held`: a DSF's blocks not full yet, still by channels in turn.
    WavPack { file: Box<wavpack::Decoder>, order: wavpack::Order, held: Vec<u8> },
}

/// A track's PCM as little-endian bytes, or its DSD, being hashed.
struct Hashing {
    src: Samples,
    fmt: decode::PcmFormat,
    md5: flac::Md5,
    /// Decoded and not hashed yet.
    bytes: Vec<u8>,
    ended: bool,
}

impl Hashing {
    fn new(track: &track::Track) -> anyhow::Result<Self> {
        let mut dec =
            decode::Decoder::open_opts(&track.path, track.subtrack, None, std::env::var("BARFOO_UNWRAP_DTS").is_ok())?;
        dec.set_range(track.start, track.end)?;
        let fmt = dec.fmt.clone();
        Ok(Self { src: Samples::Pcm(Box::new(dec)), fmt, md5: flac::Md5::new(), bytes: Vec::new(), ended: false })
    }

    /// Hash WavPack floats and DSD before conversion to integer PCM.
    fn wavpack(path: &str, order: wavpack::Order) -> anyhow::Result<Self> {
        let file = Box::new(wavpack::Decoder::open(path)?.ok_or_else(|| anyhow::anyhow!("not WavPack"))?);
        let mut fmt = file.fmt.clone();
        if file.is_dsd { fmt.rate *= 8; }
        Ok(Self { src: Samples::WavPack { file, order, held: Vec::new() }, fmt, md5: flac::Md5::new(), bytes: Vec::new(), ended: false })
    }

    /// Decodes until `least` bytes are waiting, or to the end.
    fn fill(&mut self, least: usize) -> anyhow::Result<()> {
        let dec = match &mut self.src {
            Samples::Pcm(dec) => dec,
            Samples::WavPack { file, order, held } => {
                while !self.ended && self.bytes.len() < least {
                    self.ended = !file.read()?;
                    if *order == wavpack::Order::Float {
                        if !self.ended {
                            self.bytes.extend(file.data.iter().flat_map(|v| v.to_le_bytes()));
                        }
                        continue;
                    }
                    let dsd = if self.ended { &[][..] } else { &file.dsd };
                    let wavpack::Order::Dsf { msb } = *order else {
                        self.bytes.extend_from_slice(dsd);
                        continue;
                    };
                    held.extend_from_slice(dsd);
                    let channels = self.fmt.channels as usize;
                    let group = 4096 * channels;
                    if self.ended {
                        held.resize(held.len().next_multiple_of(group), 0);
                    }
                    for group in held.chunks_exact(group) {
                        for c in 0..channels {
                            let block = group.iter().skip(c).step_by(channels);
                            self.bytes.extend(block.map(|b| if msb { *b } else { b.reverse_bits() }));
                        }
                    }
                    held.drain(..held.len() / group * group);
                }
                return Ok(());
            }
        };
        let width = (self.fmt.bits / 8) as usize;
        let shift = 32 - self.fmt.bits as u32;
        while !self.ended && self.bytes.len() < least {
            let Some(chunk) = dec.next()? else {
                self.ended = true;
                break;
            };
            flac::pack::interleaved(&mut self.bytes, &chunk.data, width, shift);
        }
        Ok(())
    }

    /// The hash, once everything is decoded.
    fn finish(mut self) -> ([u8; 16], decode::PcmFormat) {
        self.md5.update(&self.bytes);
        (self.md5.finalize(), self.fmt)
    }
}

/// A file's own MD5, and for DSD the order it was made in.
type Stored = ([u8; 16], Option<wavpack::Order>);

/// How much of a track to decode before it is hashed.
const HASHED_AT_ONCE: usize = 64 << 10;

/// MD5 of the decoded PCM, laid out the way FLAC defines its STREAMINFO signature.
fn pcm_md5(track: &track::Track) -> anyhow::Result<([u8; 16], decode::PcmFormat)> {
    let mut h = Hashing::new(track)?;
    while !h.ended {
        h.fill(HASHED_AT_ONCE)?;
        h.md5.update(&h.bytes);
        h.bytes.clear();
    }
    Ok(h.finish())
}

/// `pcm_md5` for many files, several of them at a time, as that many hashes together take little
/// longer than one. `done` gets each file, with what came with it, and its result, in order.
fn pcm_md5s(files: impl Iterator<Item = (String, Stored)>, mut done: impl FnMut(&str, Stored, anyhow::Result<([u8; 16], decode::PcmFormat)>)) {
    enum File {
        Open(Box<Hashing>),
        Done(anyhow::Result<([u8; 16], decode::PcmFormat)>),
    }
    // In order: those being read, and those that are done and wait for one before them.
    let mut at_work = std::collections::VecDeque::new();
    let mut files = files.peekable();
    while !at_work.is_empty() || files.peek().is_some() {
        let mut open = at_work.iter().filter(|(_, _, f)| matches!(f, File::Open(_))).count();
        // Not too far past a long one.
        while open < flac::ABREAST && at_work.len() < 8 * flac::ABREAST {
            let Some((path, with)) = files.next() else { break };
            read_ahead(&path);
            let hashing = match with.1 {
                Some(order) => Hashing::wavpack(&path, order),
                None => Hashing::new(&track::Track { path: path.clone(), ..Default::default() }),
            };
            let file = match hashing {
                Ok(h) => File::Open(Box::new(h)),
                Err(e) => File::Done(Err(e)),
            };
            open += matches!(file, File::Open(_)) as usize;
            at_work.push_back((path, with, file));
        }
        for (_, _, file) in &mut at_work {
            let File::Open(h) = file else { continue };
            let filled = h.fill(HASHED_AT_ONCE);
            // With less than a block left there is nothing for the others to share.
            if filled.is_err() || h.ended && h.bytes.len() < 64 {
                let File::Open(h) = std::mem::replace(file, File::Done(Err(anyhow::anyhow!("not hashed")))) else { unreachable!() };
                *file = File::Done(filled.map(|()| h.finish()));
            }
        }
        while let Some((_, _, File::Done(_))) = at_work.front() {
            let Some((path, with, File::Done(result))) = at_work.pop_front() else { unreachable!() };
            done(&path, with, result);
        }
        let mut waiting: Vec<_> = at_work
            .iter_mut()
            .filter_map(|(_, _, f)| if let File::Open(h) = f { let h = &mut **h; Some((&mut h.md5, &h.bytes[..])) } else { None })
            .collect();
        let hashed = flac::update_all(&mut waiting);
        for (_, _, file) in &mut at_work {
            if let File::Open(h) = file {
                h.bytes.drain(..hashed);
            }
        }
    }
}

/// Has the system start reading the whole file, so that several being read at once don't keep a hard
/// disk moving between them.
fn read_ahead(path: &str) {
    #[cfg(target_os = "linux")]
    if let Ok(file) = std::fs::File::open(path) {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is open. It is only advice: failure changes nothing.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
}

/// How many files are as their MD5 says, how many aren't, and how many can't be checked.
fn verify(paths: Vec<PathBuf>) -> (usize, usize, usize) {
    let (mut ok, mut bad, mut skipped) = (0, 0, 0);
    let damaged = std::cell::Cell::new(0);
    let files = scan::expand(&paths).into_iter().filter_map(|f| {
        let stored = match flacsrc::stored_md5(&f).or_else(|| demux::tak::stored_md5(&f)) {
            Some((md5, bits)) => (md5 != [0; 16] && bits > 8 && bits % 8 == 0).then_some((md5, None)),
            // A .flac that isn't one, nor anything else that plays, is damaged.
            None => match wavpack::stored_md5(&f).and_then(|s| if s.is_none() && flacsrc::is_flac(&f) { decode::Decoder::open(&f, 0).map(|_| None) } else { Ok(s) }) {
                Ok(s) => s.and_then(|s| match s.order {
                    wavpack::Order::Pcm(8) => None,
                    wavpack::Order::Pcm(_) => Some((s.md5, None)),
                    order => Some((s.md5, Some(order))),
                }),
                Err(e) => {
                    damaged.update(|n| n + 1);
                    println!("ERROR {f}: {e:#}");
                    return None;
                }
            },
        };
        match stored {
            Some(stored) => Some((f, stored)),
            None => {
                skipped += 1;
                None
            }
        }
    });
    pcm_md5s(files, |f, stored, result| match result {
        Ok((got, fmt)) => {
            let good = got == stored.0;
            *if good { &mut ok } else { &mut bad } += 1;
            println!("{}  {} Hz {} bit {} ch  {f}", if good { "OK  " } else { "FAIL" }, fmt.rate, fmt.bits, fmt.channels);
        }
        Err(e) => {
            bad += 1;
            println!("ERROR {f}: {e:#}");
        }
    });
    bad += damaged.get();
    println!("\n{ok} bit-perfect, {bad} failed, {skipped} skipped (not FLAC, WavPack or TAK, no stored MD5, or odd bit depth)");
    (ok, bad, skipped)
}

#[cfg(test)]
mod tests {
    /// A FLAC file that nothing can be made of failed; it wasn't passed over.
    #[test]
    fn verify_tells_damaged_files() {
        let dir = crate::testing::Folder::new("verify");
        crate::testing::flac(dir.join("good.flac"), &(0..20_000).map(|i| (i % 700) << 16).collect::<Vec<i32>>(), 44_100, 2, 16);
        let good = std::fs::read(dir.join("good.flac")).unwrap();
        for (name, data) in [("empty.flac", &[][..]), ("zeros.flac", &[0; 9000]), ("short.flac", &good[..30]), ("half.flac", &good[..good.len() / 2]), ("notes.wav", b"RIFF")] {
            std::fs::write(dir.join(name), data).unwrap();
        }
        let found = super::verify(vec![dir.to_path_buf()]);
        assert_eq!(found, (1, 4, 1));
    }
}
