//! Comparisons with FFmpeg's decoder, on real files and on streams made up at random.

use super::*;
use ffmpeg_next as ff;

/// What FFmpeg makes of one packet: its rate, its channels' ids, and the samples as barfoo gives
/// them.
type Theirs = std::result::Result<(u32, Vec<i32>, Vec<i32>), ff::Error>;

/// FFmpeg's samples, with its core decoded exactly even where nothing lossless goes with it.
pub fn by_ffmpeg(packets: &[Vec<u8>]) -> Vec<Theirs> {
    ff::init().unwrap();
    let codec = ff::decoder::find(ff::codec::Id::DTS).expect("FFmpeg's decoder");
    let mut ctx = ff::codec::context::Context::new_with_codec(codec);
    unsafe { (*ctx.as_mut_ptr()).flags |= ff::ffi::AV_CODEC_FLAG_BITEXACT as i32 };
    let mut dec = ctx.decoder().audio().unwrap();
    let mut frame = ff::frame::Audio::empty();
    packets
        .iter()
        .map(|p| {
            dec.send_packet(&ff::Packet::copy(p))?;
            dec.receive_frame(&mut frame)?;
            let (n, channels) = (frame.samples(), frame.channels() as usize);
            let mut out = vec![0; n * channels];
            for c in 0..channels {
                let plane = unsafe { *(*frame.as_ptr()).extended_data.add(c) };
                for (i, to) in out[c..].iter_mut().step_by(channels).enumerate() {
                    *to = match frame.format() {
                        ff::format::Sample::I32(_) => unsafe { (plane as *const i32).add(i).read() },
                        ff::format::Sample::I16(_) => (unsafe { (plane as *const i16).add(i).read() } as i32) << 16,
                        f => panic!("{f:?} from FFmpeg"),
                    };
                }
            }
            let ids = (0..channels as u32).map(|i| unsafe { ff::ffi::av_channel_layout_channel_from_index(&(*frame.as_ptr()).ch_layout, i) as i32 });
            Ok((frame.rate(), ids.collect(), out))
        })
        .collect()
}

/// Compare a stream's packets with FFmpeg's. How many could be decoded, and how many of those
/// were lossless.
fn compare(packets: &[Vec<u8>], what: &str) -> (usize, usize) {
    let (mut good, mut lossless) = (0, 0);
    let mut d = Decoder::new();
    for (n, (p, theirs)) in packets.iter().zip(by_ffmpeg(packets)).enumerate() {
        let mut out = Vec::new();
        let mut got = d.decode(p, &mut out);
        if let (Err(Error::Waiting), Ok((rate, ids, _))) = (got, &theirs) {
            // Only the core: in FFmpeg's format, as there is no other.
            let mask = d.core.speakers(&Header::read(p).unwrap()).unwrap().iter().fold(0, |m, s| m | 1 << s);
            d.format = Some(Format { rate: *rate, bits: 24, channels: speaker::channels(mask) });
            assert_eq!(&d.format().unwrap().chmap(), ids, "{what}, packet {n}: channels");
            d.reset();
            got = d.decode(p, &mut out);
        }
        match (got, theirs) {
            (Ok(g), Ok((rate, ids, samples))) => {
                let f = d.format().unwrap();
                assert_eq!((f.rate, f.chmap(), g.samples), (rate, ids, samples.len() / f.channels()), "{what}, packet {n}");
                if let Some(at) = out.iter().zip(&samples).position(|(a, b)| a != b) {
                    if std::env::var("BARFOO_DTS_ROUND").is_ok() {
                        println!("ours {:x?}\ntheirs {:x?}", out[at % f.channels()..].iter().step_by(f.channels()).take(40).collect::<Vec<_>>(), samples[at % f.channels()..].iter().step_by(f.channels()).take(40).collect::<Vec<_>>());
                    }
                    let (c, wrong) = (f.channels(), out.iter().zip(&samples).filter(|(a, b)| a != b).count());
                    panic!("{what}, packet {n}: sample {} of channel {} is {:x} and not {:x}; {wrong} of {} are wrong, sound: {}", at / c, at % c, out[at], samples[at], out.len(), g.sound);
                }
                good += 1;
                lossless += usize::from(g.sound);
            }
            (Err(_), Err(_)) => {}
            (ours, theirs) => panic!("{what}, packet {n} of {}: {ours:?}, but FFmpeg {:?}", packets.len(), theirs.map(|t| (t.0, t.1, t.2.len()))),
        }
    }
    (good, lossless)
}

/// The DTS packets of a file.
pub fn packets(path: &str) -> Vec<Vec<u8>> {
    ff::init().unwrap();
    let mut ictx = ff::format::input(path).unwrap();
    let stream = ictx.streams().find(|s| s.parameters().id() == ff::codec::Id::DTS).expect("a DTS stream").index();
    let mut all = Vec::new();
    let mut p = ff::Packet::empty();
    while p.read(&mut ictx).is_ok() {
        if p.stream() == stream {
            all.push(p.data().unwrap().to_vec());
        }
    }
    all
}

/// Files of one's own, whose paths are in `BARFOO_DTS_FILES`, separated by colons.
#[test]
#[ignore = "needs files"]
fn files_as_ffmpeg() {
    for path in std::env::var("BARFOO_DTS_FILES").unwrap().split(':') {
        let packets = packets(path);
        let (good, lossless) = compare(&packets, path);
        println!("{path}: {} packets, {good} decoded, {lossless} lossless", packets.len());
    }
}

/// xorshift64*: the same streams every time.
pub struct Rng(pub u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// One of `from` to `to`.
    fn from(&mut self, from: usize, to: usize) -> usize {
        from + ((self.next() >> 16) % (to - from + 1) as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.from(1, n) == 1
    }

    fn of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.from(0, all.len() - 1)]
    }
}

#[derive(Default)]
struct Writer {
    data: Vec<u8>,
    len: usize,
}

impl Writer {
    fn put(&mut self, n: u32, v: u32) {
        for bit in (0..n).rev() {
            if self.len % 8 == 0 {
                self.data.push(0);
            }
            self.data[self.len / 8] |= ((v >> bit & 1) as u8) << (7 - self.len % 8);
            self.len += 1;
        }
    }

    fn flag(&mut self, v: bool) -> bool {
        self.put(1, v as u32);
        v
    }

    fn random(&mut self, n: usize, rng: &mut Rng) {
        (0..n).for_each(|_| self.put(1, rng.next() as u32 & 1));
    }

    fn rice(&mut self, rng: &mut Rng, k: u32) {
        let long = if rng.one_in(300) { rng.from(0, 200) } else { rng.from(0, 3) };
        (0..long).for_each(|_| self.put(1, 0));
        self.put(1, 1);
        self.put(k, rng.next() as u32);
    }

    fn align(&mut self, bytes: usize) {
        while self.len % (8 * bytes) != 0 {
            self.put(1, 0);
        }
    }

    /// Fill a header that began at the byte `start` up and end it with its check, which counts
    /// from the byte `from` on. Its length.
    fn check(&mut self, start: usize, from: usize) -> usize {
        self.align(1);
        let crc = bits::crc16(&self.data[from..]);
        self.put(16, crc as u32);
        self.data.len() - start
    }

    /// Set bits written before.
    fn set(&mut self, at: usize, n: u32, v: usize) {
        for i in 0..n as usize {
            let mask = 0x80 >> ((at + i) % 8);
            self.data[(at + i) / 8] &= !mask;
            if v >> (n as usize - 1 - i) & 1 == 1 {
                self.data[(at + i) / 8] |= mask;
            }
        }
    }

    /// Any of a Huffman code's values from `from` to `to`. Which one.
    fn code(&mut self, rng: &mut Rng, book: codes::Book, from: i32, to: i32) -> i32 {
        let good: Vec<usize> = (0..book.len()).filter(|i| (from..=to).contains(&(book[*i].0 as i32))).collect();
        // The short ones, as in music, or any.
        let i = if rng.one_in(2) { *good.iter().min_by_key(|i| book[**i].1).unwrap() } else { rng.of(&good) };
        let before: usize = book[..i].iter().map(|c| 1 << (16 - c.1)).sum();
        self.put(book[i].1 as u32, (before >> (16 - book[i].1)) as u32);
        book[i].0 as i32
    }

    fn scale(&mut self, rng: &mut Rng, kind: usize, before: i32, most: i32) -> i32 {
        match codes::SCALE.get(kind) {
            Some(book) => before + self.code(rng, book, -before, most - before),
            None => {
                let v = rng.from(0, most as usize);
                self.put(kind as u32 + 1, v as u32);
                v as i32
            }
        }
    }
}

/// A made-up core's kind, the same for a whole stream.
#[derive(Clone, Copy, Debug)]
struct Kind {
    arrangement: usize,
    rate: u32,
    lfe: bool,
    blocks: usize,
    extra: Extra,
    x96: bool,
    /// Extensions lie in the extension substream.
    outside: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Extra {
    None,
    Xch,
    /// The added speakers, and whether the core's surrounds are at the sides.
    Xxch(u32, bool),
}

impl Kind {
    fn random(rng: &mut Rng) -> Kind {
        let arrangement = rng.from(0, 9);
        let x96 = rng.one_in(3);
        let extra = match rng.from(0, 2) {
            0 if !matches!(arrangement, 6 | 7) => Extra::Xch,
            // FFmpeg takes no more than two.
            1 if !matches!(arrangement, 6 | 7) => Extra::Xxch(rng.of(&[1 << 6, 3 << 7, 3 << 13]), false),
            2 if arrangement == 9 => Extra::Xxch(3 << 7, true),
            _ => Extra::None,
        };
        // Only one kind fits inside the core.
        let outside = matches!(extra, Extra::Xxch(..)) && (x96 || rng.one_in(2));
        let x96 = x96 && extra != Extra::Xch;
        let rate = if x96 { 48_000 } else { rng.of(&[44_100, 48_000, 32_000]) };
        // FFmpeg copies the LFE's past over itself in frames of 8.
        let blocks = rng.of(&[8, 16, 24, 32]);
        Kind { arrangement, rate, lfe: blocks > 8 && rng.one_in(2), blocks, extra, x96, outside }
    }

    fn speakers(&self) -> u32 {
        let mut mask = [1, 6, 6, 6, 6, 7, 0x46, 0x47, 0x1e, 0x1f][self.arrangement] | (self.lfe as u32) << 5;
        match self.extra {
            Extra::None => {}
            Extra::Xch => mask |= 1 << 6,
            Extra::Xxch(added, sides) => {
                if sides {
                    mask = mask & !0x18 | 3 << 9;
                }
                mask |= added;
            }
        }
        mask
    }
}

/// A core frame, and the parts of it that lie outside: XXCH and X96.
fn core_frame(rng: &mut Rng, k: &Kind, goes_on: bool) -> (Vec<u8>, Vec<(u32, Vec<u8>)>) {
    loop {
        let mut w = Writer::default();
        let mut outside = Vec::new();
        let crc = rng.one_in(3);
        let part_syncs = rng.one_in(2);
        let dynamic = rng.one_in(3);
        let channels = [1, 2, 2, 2, 2, 3, 3, 4, 4, 5][k.arrangement];
        let xxch_inside = matches!(k.extra, Extra::Xxch(..)) && !k.outside;
        let inside = match k.extra {
            Extra::Xch => Some(0),
            _ if xxch_inside => Some(6),
            _ if k.x96 && !k.outside => Some(2),
            _ => None,
        };
        w.put(32, core::SYNC);
        w.put(6, 63);
        w.flag(crc);
        w.put(7, k.blocks as u32 - 1);
        w.put(14, 0);
        w.put(6, k.arrangement as u32);
        w.put(4, match k.rate { 32_000 => 3, 44_100 => 8, _ => 13 });
        w.put(5, rng.of(&[15, 24, 31]));
        w.put(1, 0);
        w.flag(dynamic);
        w.put(3, 0);
        w.put(3, inside.unwrap_or(0));
        w.flag(inside.is_some());
        w.flag(part_syncs);
        w.put(2, 2 * k.lfe as u32);
        w.flag(goes_on);
        if crc {
            w.random(16, rng);
        }
        w.random(1, rng);
        w.put(6, 7 << 2);
        w.put(3, rng.of(&[0, 1, 2, 3, 5, 6]));
        w.put(2, if rng.one_in(3) { rng.from(0, 3) as u32 } else { 0 });
        w.put(4, 0);
        // Four parts at most in each subframe.
        let mut parts = Vec::new();
        while parts.iter().sum::<usize>() < k.blocks / 8 {
            parts.push(rng.from(1, 4.min(k.blocks / 8 - parts.iter().sum::<usize>())));
        }
        w.put(4, parts.len() as u32 - 1);
        w.put(3, channels as u32 - 1);
        let frame = Frame { crc, part_syncs, dynamic, lfe: k.lfe };
        let mut all = Vec::new();
        core_channels(&mut w, rng, &frame, &parts, &mut all, channels, None);
        w.align(4);
        let start = w.data.len();
        match k.extra {
            Extra::None => {}
            Extra::Xch => {
                w.put(32, 0x5a5a_5a5a);
                w.put(10, 0);
                w.put(7, 8);
                core_channels(&mut w, rng, &frame, &parts, &mut all, 1, None);
                w.align(4);
                while w.data.len() - start < 96 {
                    w.put(32, 0);
                }
                let size = w.data.len() - start;
                if size > 1024 {
                    continue;
                }
                w.set(8 * start + 32, 10, size - 1);
            }
            Extra::Xxch(added, sides) => {
                let mut own = Writer::default();
                let to = if xxch_inside { &mut w } else { &mut own };
                let base = Kind { extra: Extra::None, ..*k }.speakers();
                write_xxch(to, rng, &frame, &parts, &mut all, if sides { base & !0x18 | 3 << 9 } else { base }, added);
                to.align(4);
                if !xxch_inside {
                    outside.push((0x40, own.data));
                }
            }
        }
        if k.x96 {
            let mut own = Writer::default();
            if k.outside {
                write_x96_outside(&mut own, rng, &frame, &parts, all.len());
                own.align(4);
                outside.push((0x80, own.data));
            } else {
                w.put(32, 0x1d95_f262);
                w.put(12, 0);
                let revision = rng.from(1, 8) as u32;
                w.put(4, revision);
                x96_channels(&mut w, rng, &frame, &parts, 0, all.len(), revision, false);
                w.align(4);
                while w.data.len() - start < 96 {
                    w.put(32, 0);
                }
                let size = w.data.len() - start;
                if size > 4096 {
                    continue;
                }
                w.set(8 * start + 32, 12, size - 1);
            }
        }
        while w.data.len() < 96 {
            w.put(32, 0);
        }
        if w.data.len() > 16384 || outside.iter().any(|(what, d)| d.len() > if *what == 0x80 { 4096 } else { 16384 }) {
            continue;
        }
        let size = w.data.len() - 1;
        w.set(46, 14, size);
        return (w.data, outside);
    }
}

struct Frame {
    crc: bool,
    part_syncs: bool,
    dynamic: bool,
    lfe: bool,
}

#[derive(Default)]
struct Coded {
    bands: usize,
    vectors: usize,
    joint: usize,
    transition: usize,
    scale: usize,
    allocation: usize,
    choice: [usize; 10],
}

const CHOICES: [usize; 10] = [1, 3, 3, 3, 3, 7, 7, 7, 7, 7];
const LEVELS: [u32; 7] = [3, 5, 7, 9, 13, 17, 25];

fn write_choices(w: &mut Writer, rng: &mut Rng, set: &mut [Coded], count: usize) {
    for i in 0..count {
        for c in &mut *set {
            c.choice[i] = rng.from(0, CHOICES[i]);
            w.put(core::CHOICE_BITS[i], c.choice[i] as u32);
        }
    }
}

fn write_quantised(w: &mut Writer, rng: &mut Rng, choice: &[usize; 10], allocation: usize) {
    if allocation <= 10 {
        if let Some(book) = codes::SAMPLES[allocation - 1].get(choice[allocation - 1]) {
            (0..8).for_each(|_| { w.code(rng, book, -128, 127); });
            return;
        }
        if allocation <= 7 {
            let most = LEVELS[allocation - 1].pow(4) as usize - 1;
            (0..2).for_each(|_| w.put([7, 10, 12, 13, 15, 17, 19][allocation - 1], rng.from(0, most) as u32));
            return;
        }
    }
    w.random(8 * (allocation - 3), rng);
}

/// `count` channels more, as the core's or an extension's; `xxch` is where that one's header
/// begins, whose length and check are still to be written.
fn core_channels(w: &mut Writer, rng: &mut Rng, f: &Frame, parts: &[usize], all: &mut Vec<Coded>, count: usize, xxch: Option<(usize, bool)>) {
    let first = all.len();
    for _ in 0..count {
        all.push(Coded { bands: rng.from(2, 32), vectors: rng.from(1, 32), ..Coded::default() });
    }
    let end = all.len();
    let set = &mut all[first..];
    set.iter().for_each(|c| w.put(5, c.bands as u32 - 2));
    set.iter().for_each(|c| w.put(5, c.vectors as u32 - 1));
    for c in &mut *set {
        let base = if xxch.is_some() { first - 1 } else { 0 };
        let v = if rng.one_in(3) { rng.from(1, 7.min(end - base)) } else { 0 };
        w.put(3, v as u32);
        c.joint = if v > 0 { v + base } else { 0 };
    }
    for c in &mut *set {
        c.transition = rng.from(0, 3);
        w.put(2, c.transition as u32);
    }
    for c in &mut *set {
        c.scale = rng.from(0, 6);
        w.put(3, c.scale as u32);
    }
    for c in &mut *set {
        c.allocation = rng.from(0, 6);
        w.put(3, c.allocation as u32);
    }
    write_choices(w, rng, set, 10);
    for (i, choices) in CHOICES.iter().enumerate() {
        set.iter().filter(|c| c.choice[i] < *choices).for_each(|_| w.put(2, rng.from(0, 3) as u32));
    }
    match xxch {
        Some((start, check)) => {
            w.align(1);
            let size = w.data.len() - start + 2 * check as usize;
            w.set(8 * start, 7, size - 1);
            if check {
                w.check(start, start);
            }
        }
        None if f.crc => w.random(16, rng),
        None => {}
    }
    for &parts in parts {
        if first == 0 {
            w.put(2, parts as u32 - 1);
            w.put(3, 0);
        }
        let predicted: Vec<Vec<bool>> = (first..end).map(|c| (0..all[c].bands).map(|_| w.flag(rng.one_in(3))).collect()).collect();
        predicted.iter().flatten().filter(|p| **p).for_each(|_| w.random(12, rng));
        // Mostly few bits, or the frame gets too long.
        let most = if rng.one_in(4) { 26 } else { 9 };
        let allocations: Vec<Vec<usize>> = all[first..]
            .iter()
            .map(|c| {
                (0..c.vectors)
                    .map(|_| match codes::ALLOCATION.get(c.allocation) {
                        Some(book) => w.code(rng, book, 0, most) as usize,
                        None => {
                            let v = rng.from(0, (most as usize).min((1 << (c.allocation - 1)) - 1));
                            w.put(c.allocation as u32 - 1, v as u32);
                            v
                        }
                    })
                    .collect()
            })
            .collect();
        let transitions: Vec<Vec<bool>> = (all[first..].iter().zip(&allocations))
            .map(|(c, a)| a.iter().map(|a| parts > 1 && *a > 0 && w.code(rng, codes::TRANSITION[c.transition], 0, 3) > 0).collect())
            .collect();
        let loud = rng.one_in(3);
        for (i, c) in all[first..].iter().enumerate() {
            let most = match (c.scale == 6, loud) { (false, true) => 62, (false, false) => 35, (true, true) => 124, _ => 70 };
            let mut index = 0;
            for band in 0..c.bands.max(c.vectors) {
                let own = band < c.vectors;
                if !own || allocations[i][band] > 0 {
                    index = w.scale(rng, c.scale, index, most);
                }
                if own && transitions[i][band] {
                    index = w.scale(rng, c.scale, index, most);
                }
            }
        }
        write_joints(w, rng, first, end, |c| (all[c].joint, all[c].bands));
        if f.dynamic && first == 0 {
            w.random(8, rng);
        }
        if f.crc {
            w.random(16, rng);
        }
        for c in &all[first..] {
            (c.vectors..c.bands).for_each(|_| w.random(10, rng));
        }
        if first == 0 && f.lfe {
            w.random(8 * 4 * parts, rng);
            w.put(8, rng.from(0, 124) as u32);
        }
        for part in 0..parts {
            for (c, a) in all[first..].iter().zip(&allocations) {
                a.iter().filter(|a| **a > 0).for_each(|a| write_quantised(w, rng, &c.choice, *a));
            }
            if part + 1 == parts || f.part_syncs {
                w.put(16, 0xffff);
            }
        }
    }
}

fn write_joints(w: &mut Writer, rng: &mut Rng, first: usize, end: usize, of: impl Fn(usize) -> (usize, usize)) {
    let kinds: Vec<usize> = (first..end).filter(|c| of(*c).0 > 0).map(|_| rng.from(0, 6)).collect();
    kinds.iter().for_each(|k| w.put(3, *k as u32));
    for (c, kind) in (first..end).filter(|c| of(*c).0 > 0).zip(kinds) {
        for _ in of(c).1..of(of(c).0 - 1).1 {
            match codes::SCALE.get(kind) {
                Some(book) => { w.code(rng, book, -64, 64); }
                None => w.put(kind as u32 + 1, rng.from(0, 63) as u32),
            }
        }
    }
}

fn write_xxch(w: &mut Writer, rng: &mut Rng, f: &Frame, parts: &[usize], all: &mut Vec<Coded>, core: u32, added: u32) {
    let start = w.data.len();
    w.put(32, 0x4700_4a03);
    w.put(6, 0);
    let check = w.flag(rng.one_in(2));
    let mask_bits = rng.from(16, 28) as u32;
    w.put(5, mask_bits - 1);
    w.put(2, 0);
    let size_at = w.len;
    w.put(14, 0);
    w.put(mask_bits, core);
    w.align(1);
    let head = w.data.len();
    let count = added.count_ones() as usize;
    let mut set = Writer::default();
    set.put(7, 0);
    set.put(3, count as u32 - 1);
    set.put(mask_bits - 6, added >> 6);
    if set.flag(rng.one_in(2)) {
        set.flag(rng.one_in(2));
        set.put(6, rng.from(11, 61) as u32);
        let to: Vec<u32> = (0..count).map(|_| rng.next() as u32 & core).collect();
        to.iter().for_each(|t| set.put(mask_bits, *t));
        for _ in 0..to.iter().map(|t| t.count_ones()).sum() {
            set.random(1, rng);
            set.put(6, rng.from(0, 61) as u32);
        }
    }
    core_channels(&mut set, rng, f, parts, all, count, Some((0, check)));
    set.align(1);
    let size = set.data.len();
    w.set(size_at, 14, size - 1);
    w.set(8 * start + 32, 6, head + 2 - start - 1);
    w.check(start, start + 4);
    set.data.iter().for_each(|b| w.put(8, *b as u32));
}

fn write_x96_outside(w: &mut Writer, rng: &mut Rng, f: &Frame, parts: &[usize], channels: usize) {
    let revision = rng.from(1, 8) as u32;
    let check = rng.one_in(2);
    // In sets of up to four channels.
    let mut sets = Vec::new();
    let mut first = 0;
    while first < channels {
        let count = rng.from(1.max((channels - first).saturating_sub(4 * (3 - sets.len()))), 4.min(channels - first));
        let mut set = Writer::default();
        x96_channels(&mut set, rng, f, parts, first, first + count, revision, check);
        set.align(1);
        sets.push((count, set.data));
        first += count;
        assert!(sets.len() <= 4);
    }
    w.put(32, 0x1d95_f262);
    w.put(6, 0);
    w.put(4, revision);
    w.flag(check);
    w.put(2, sets.len() as u32 - 1);
    sets.iter().for_each(|s| w.put(12, s.1.len() as u32 - 1));
    sets.iter().for_each(|s| w.put(3, s.0 as u32 - 1));
    w.align(1);
    let size = w.data.len() + 2;
    w.set(32, 6, size - 1);
    w.check(0, 4);
    sets.iter().flat_map(|s| &s.1).for_each(|b| w.put(8, *b as u32));
}

/// `check`: for one outside the core, whether its header has one.
fn x96_channels(w: &mut Writer, rng: &mut Rng, f: &Frame, parts: &[usize], first: usize, end: usize, revision: u32, check: bool) {
    // Inside the core a set is all of the channels and the writer has its header already.
    let outside = w.len == 0;
    if outside {
        w.put(7, 0);
    }
    let fine = w.flag(rng.one_in(2));
    let from = if revision < 8 { rng.from(0, 27) } else { 32 };
    if revision < 8 {
        w.put(5, from as u32);
    }
    let mut set: Vec<Coded> = (0..end).map(|_| Coded { bands: rng.from(32, 64), ..Coded::default() }).collect();
    if first > 0 {
        // Those before are another set's, whose bands aren't known here.
        set.iter_mut().for_each(|c| c.bands = 0);
        set[first..].iter_mut().for_each(|c| c.bands = rng.from(32, 64));
    }
    set[first..].iter().for_each(|c| w.put(6, c.bands as u32 - 1));
    for c in &mut set[first..] {
        // One further back would be the other set's.
        let v = if rng.one_in(3) { rng.from(1 + usize::from(first > 0), end - first.saturating_sub(1)) } else { 0 };
        w.put(3, v as u32);
        c.joint = if v > 0 { v + first.saturating_sub(1) } else { 0 };
    }
    for c in &mut set[first..] {
        c.scale = rng.from(0, 5);
        w.put(3, c.scale as u32);
    }
    for c in &mut set[first..] {
        c.allocation = rng.from(0, 7);
        w.put(3, c.allocation as u32);
    }
    write_choices(w, rng, &mut set[first..], if fine { 10 } else { 6 });
    if outside {
        w.align(1);
        let size = w.data.len() + 2 * check as usize;
        w.set(0, 7, size - 1);
        if check {
            w.check(0, 0);
        }
    } else if f.crc {
        w.random(16, rng);
    }
    for &parts in parts {
        let predicted: Vec<bool> = set[first..].iter().flat_map(|c| from..c.bands).map(|_| w.flag(rng.one_in(3))).collect();
        predicted.iter().filter(|p| **p).for_each(|_| w.random(12, rng));
        let (kind, bits, most) = if fine { (7, 4, 11) } else { (5, 3, 7) };
        let allocations: Vec<Vec<usize>> = set[first..]
            .iter()
            .map(|c| {
                let mut v = 0;
                (from..c.bands)
                    .map(|_| {
                        match codes::SAMPLES[kind].get(c.allocation) {
                            Some(book) => v += w.code(rng, book, -v, most - v),
                            None => {
                                v = rng.from(0, most as usize) as i32;
                                w.put(bits, v as u32);
                            }
                        }
                        v as usize
                    })
                    .collect()
            })
            .collect();
        for c in &set[first..] {
            let mut index = 0;
            for _ in from..c.bands {
                index = w.scale(rng, c.scale, index, 45);
            }
        }
        write_joints(w, rng, first, end, |c| (set[c].joint, set[c].bands));
        if f.crc {
            w.random(16, rng);
        }
        for a in allocations.iter().flatten().filter(|a| **a == 1) {
            w.random(10 * a * parts.div_ceil(2), rng);
        }
        for part in 0..parts {
            for (c, a) in set[first..].iter().zip(&allocations) {
                a.iter().filter(|a| **a > 1).for_each(|a| write_quantised(w, rng, &c.choice, a - 1));
            }
            if part + 1 == parts || f.part_syncs {
                w.put(16, 0xffff);
            }
        }
    }
}

/// An extension substream with these parts, by their bits in the mask. `sync`: what it says of a
/// lossless part's beginning.
fn exss(rng: &mut Rng, parts: &[(u32, Vec<u8>)], full: bool, speakers: bool, sync: Option<(usize, u32)>) -> Vec<u8> {
    let mut w = Writer::default();
    w.put(32, exss::SYNC);
    w.random(8, rng);
    let index = 0;
    w.put(2, index);
    let total: usize = parts.iter().map(|p| p.1.len()).sum();
    let wide = 4 * w.flag(total > 60_000 || rng.one_in(3)) as u32;
    let sizes_at = w.len;
    w.put(8 + wide, 0);
    w.put(16 + wide, 0);
    if w.flag(full) {
        w.random(5, rng);
        if w.flag(rng.one_in(2)) {
            w.random(36, rng);
        }
        w.put(6, 0);
        if w.flag(rng.one_in(2)) {
            w.random(8, rng);
        }
        w.flag(false);
    }
    w.put(16 + wide, total as u32 - 1);
    let start = w.len;
    w.put(9, 0);
    w.put(3, 0);
    if full {
        if w.flag(rng.one_in(2)) {
            w.random(4, rng);
        }
        if w.flag(rng.one_in(2)) {
            w.random(24, rng);
        }
        if w.flag(rng.one_in(2)) {
            w.put(10, 2);
            w.random(24, rng);
        }
        w.random(9, rng);
        w.put(8, if speakers { 7 } else { 1 });
        if w.flag(speakers) {
            w.put(2, 0);
            let mask = w.flag(rng.one_in(2));
            if mask {
                w.put(2, 3);
                w.random(16, rng);
            }
            w.put(3, mask as u32);
            if mask {
                // Two pairs of speakers that are elsewhere, each out of three channels.
                w.put(16, 6);
                w.put(5, 2);
                for _ in 0..4 {
                    w.put(3, 5);
                    w.random(10, rng);
                }
            }
        } else {
            w.put(3, 2);
        }
    }
    if w.flag(rng.one_in(2)) {
        w.random(8, rng);
    }
    if w.flag(rng.one_in(2)) {
        w.random(5, rng);
    }
    let mask: u32 = parts.iter().map(|p| p.0).sum();
    if mask == 0x200 && rng.one_in(2) {
        w.put(2, 1);
    } else {
        w.put(2, 0);
        w.put(12, mask);
    }
    for (what, data) in parts {
        let bits = match what { 0x80 => 12, 0x200 => 16 + wide, _ => 14 };
        w.put(bits, data.len() as u32 - 1);
        if *what == 0x200 {
            if let Some((at, delay)) = sync {
                w.put(1, 1);
                w.random(4, rng);
                w.put(5, 7);
                w.put(8, delay);
                w.put(16 + wide, at as u32);
            } else {
                w.put(1, 0);
            }
        }
    }
    if mask & 0x200 != 0 {
        w.put(3, 1);
    }
    w.align(1);
    let long = (w.len - start).div_ceil(8);
    w.set(start, 9, long - 1);
    while (w.len - start) < 8 * long {
        w.put(1, 0);
    }
    // FFmpeg wants all parts to begin at whole words.
    w.align(1);
    while w.data.len() % 4 != 2 {
        w.put(8, 0);
    }
    let head = w.data.len() + 2;
    w.set(sizes_at, 8 + wide, head - 1);
    w.set(sizes_at + 8 + wide as usize, 16 + wide, head + total - 1);
    w.check(0, 5);
    parts.iter().for_each(|p| w.data.extend_from_slice(&p.1));
    w.data
}

fn round(name: &str, rounds: std::ops::Range<u64>, mut one: impl FnMut(&mut Rng, u64)) {
    // To try a single one again: BARFOO_DTS_ROUND.
    let only: Option<u64> = std::env::var("BARFOO_DTS_ROUND").ok().and_then(|r| r.parse().ok());
    for r in rounds.filter(|r| only.is_none_or(|o| o == *r)) {
        let seed = name.bytes().fold(r + 1, |s, b| s.wrapping_mul(0x100_0000_01b3) ^ b as u64);
        one(&mut Rng(seed | 1), r);
    }
}

#[test]
fn random_cores_as_ffmpeg() {
    round("cores", 0..400, |rng, r| {
        let k = Kind::random(rng);
        let packets: Vec<Vec<u8>> = (0..6)
            .map(|n| {
                let (mut frame, outside) = {
                    let goes_on = n > 0 && !rng.one_in(3);
                    core_frame(rng, &k, goes_on)
                };
                if !outside.is_empty() {
                    let full = n == 0 || rng.one_in(2);
                    frame.extend(exss(rng, &outside, full, true, None));
                }
                frame
            })
            .collect();
        assert_eq!(compare(&packets, &format!("round {r}, {k:?}")).0, 6);
    });
}

/// A made-up lossless stream's kind.
#[derive(Clone, Debug)]
struct Lossless {
    core: Option<Kind>,
    /// Each set's speakers, and which of its channels are whole.
    sets: Vec<(u32, u32)>,
    /// Of one band.
    rate: u32,
    two_bands: bool,
    pcm_bits: u32,
    storage_bits: u32,
    /// Samples of a frame in one band: two to the power of this.
    samples: u32,
    speakers: bool,
    /// With an extension that barfoo doesn't have.
    other: bool,
}

impl Lossless {
    fn random(rng: &mut Rng) -> Self {
        let storage_bits = rng.of(&[16, 20, 24, 24]);
        let pcm_bits = rng.from(12, storage_bits) as u32;
        let mut l = Lossless { core: None, sets: vec![], rate: 48_000, two_bands: false, pcm_bits, storage_bits: storage_bits as u32, samples: 9, speakers: true, other: false };
        let mut rest: Vec<u32> = [0x6, 0x7, 0x1f, 0x3f, 0x60f].into_iter().collect();
        if rng.one_in(3) {
            (l.rate, l.two_bands) = rng.of(&[(44_100, false), (48_000, false), (96_000, false), (88_200, false), (96_000, true), (88_200, true)]);
            l.samples = rng.from(7, 11) as u32;
            if rng.one_in(4) {
                l.speakers = false;
                rest = vec![6];
            }
        } else {
            let mut k = Kind::random(rng);
            // FFmpeg passes over X96 here.
            (k.blocks, k.x96) = (rng.of(&[8, 16, 32]), false);
            k.lfe &= k.blocks > 8;
            k.outside = matches!(k.extra, Extra::Xxch(..)) && rng.one_in(2);
            l.samples = 5 + k.blocks.ilog2();
            l.rate = k.rate;
            if k.rate == 48_000 && rng.one_in(2) {
                (l.rate, l.two_bands) = (96_000, rng.one_in(2));
                l.samples += 1;
            }
            let mut mask = k.speakers();
            if mask & 0x618 == 0x18 && rng.one_in(2) {
                mask = mask & !0x18 | 0x600;
            }
            rest = vec![mask];
            l.core = Some(k);
        }
        let mask = rng.of(&rest);
        let whole = if l.core.is_some() { rng.next() as u32 >> rng.of(&[0, 32 - mask.count_ones()]) } else { !0 };
        l.sets.push((mask, whole & all(mask)));
        for more in [0x180, 0xa000, 0x40] {
            if l.speakers && rng.one_in(2) && mask & more == 0 && l.sets.len() < 3 {
                l.sets.push((more, all(more)));
            }
        }
        l
    }
}

fn all(mask: u32) -> u32 {
    (1 << mask.count_ones()) - 1
}

/// How a set's segment is coded, for the next one to go on with.
#[derive(Clone, Default)]
struct Coded2 {
    same: bool,
    kinds: Vec<Coding>,
}

#[derive(Clone, Default)]
struct Coding {
    rice: bool,
    large: u32,
    first: u32,
    rest: u32,
    firsts: usize,
}

struct BandPlan {
    adaptive: Vec<usize>,
    low_bits: Vec<u32>,
    low_bytes: usize,
}

fn write_xll(rng: &mut Rng, l: &Lossless) -> Vec<u8> {
    let segment = rng.from(4.max(l.samples as usize - 7), 9.min(l.samples as usize)) as u32;
    let segments = l.samples - segment;
    let count = 1usize << segment;
    let checks = rng.from(0, 3) as u32;
    let low = rng.one_in(2);
    let mask_bits = rng.from(16, 28) as u32;
    let (size_bits, bands) = (18, 1 + l.two_bands as usize);
    let mut w = Writer::default();
    w.put(32, 0x41a2_9547);
    w.put(4, 0);
    w.put(8, 0);
    w.put(5, 23);
    let size_at = w.len;
    w.put(24, 0);
    w.put(4, l.sets.len() as u32 - 1);
    w.put(4, segments);
    w.put(4, segment);
    w.put(5, size_bits - 1);
    w.put(2, checks);
    w.flag(low);
    w.put(5, mask_bits - 1);
    if low {
        w.put(4, if rng.one_in(3) { rng.from(1, 12) as u32 } else { 0 });
    }
    w.align(1);
    let head = w.data.len() + 2;
    w.set(36, 8, head - 1);
    // The sets' headers.
    let mut sets = Writer::default();
    let mut plans = Vec::new();
    let mut before = 0;
    for (i, (mask, whole)) in l.sets.iter().enumerate() {
        let channels = mask.count_ones() as usize;
        let mut s = Writer::default();
        s.put(10, 0);
        s.put(4, channels as u32 - 1);
        // The first channel is the lowest bit.
        s.put(channels as u32, *whole);
        s.put(5, l.pcm_bits - 1);
        s.put(5, l.storage_bits - 1);
        let rate = l.rate << l.two_bands as u32;
        s.put(4, xll::RATES.iter().position(|r| *r == rate).unwrap() as u32);
        s.put(4, 0);
        let mut mixed = false;
        if l.speakers {
            s.flag(i == 0);
            let mix = s.flag(rng.one_in(2));
            mixed = mix && s.flag(!rng.one_in(4));
            let mut to = before;
            if mix && i == 0 {
                let kind = rng.from(0, 6);
                s.put(3, kind as u32);
                to = [1, 2, 2, 3, 3, 4, 4][kind];
            }
            s.flag(l.sets.len() > 1 || rng.one_in(2));
            if mix {
                for _ in 0..to {
                    if i > 0 {
                        s.flag(!rng.one_in(8));
                        s.put(8, rng.from(150, 241) as u32);
                    }
                    for _ in 0..channels {
                        s.random(1, rng);
                        s.put(8, if rng.one_in(3) { 0 } else { rng.from(0, 241) as u32 });
                    }
                }
            }
            s.flag(true);
            s.put(mask_bits, *mask);
        } else {
            s.flag(false);
        }
        before += channels;
        if l.two_bands {
            s.flag(false);
        }
        let mut plan = Vec::new();
        for band in 0..bands {
            if s.flag(rng.one_in(2)) && channels > 1 {
                let bits = (channels - 1).ilog2() + 1;
                let mut order: Vec<usize> = (0..channels).collect();
                (1..channels).for_each(|c| order.swap(c, rng.from(0, c)));
                order.iter().for_each(|o| s.put(bits, *o as u32));
                for _ in 0..channels / 2 {
                    if s.flag(rng.one_in(2)) {
                        s.random(7, rng);
                    }
                }
            }
            let adaptive: Vec<usize> = (0..channels).map(|_| if rng.one_in(2) { 0 } else { rng.from(1, 15) }).collect();
            adaptive.iter().for_each(|a| s.put(4, *a as u32));
            adaptive.iter().filter(|a| **a == 0).for_each(|_| s.put(2, rng.from(0, 3) as u32));
            for _ in 0..adaptive.iter().sum() {
                let most = rng.of(&[254, 80, 80]);
                s.put(8, rng.from(0, most) as u32);
            }
            if mixed && band > 0 {
                s.flag(rng.one_in(2));
            }
            let (mut low_bits, mut low_bytes) = (vec![0; channels], 0);
            if if band > 0 { s.flag(rng.one_in(2)) } else { low } {
                low_bits.fill_with(|| if rng.one_in(3) { 0 } else { rng.from(1, 8) as u32 });
                low_bytes = (low_bits.iter().sum::<u32>() as usize * count).div_ceil(8);
                s.put(size_bits, low_bytes as u32);
                if low_bytes > 0 && checks > 1 + band as u32 {
                    low_bytes += 2;
                }
                low_bits.iter().for_each(|b| s.put(4, *b));
            }
            if if band > 0 { s.flag(rng.one_in(2)) } else { low } {
                (0..channels).for_each(|_| s.put(4, if rng.one_in(2) { 0 } else { rng.from(1, 4) as u32 }));
            }
            plan.push(BandPlan { adaptive, low_bits, low_bytes });
        }
        plans.push((plan, Coded2::default()));
        s.align(1);
        let size = s.data.len() + 2;
        s.set(0, 10, size - 1);
        s.check(0, 0);
        sets.data.extend(s.data);
    }
    // The parts.
    let parameter_bits = 4 + u32::from(l.storage_bits > 16 || l.sets.len() > 1 || l.two_bands);
    let mut parts = Vec::new();
    for band in 0..bands {
        for part in 0..1 << segments {
            for (plan, coded) in &mut plans {
                parts.push(write_part(rng, &plan[band], coded, count, part == 0, band > 0, parameter_bits));
            }
        }
    }
    let mut navi = Writer::default();
    parts.iter().for_each(|p| navi.put(size_bits, p.len() as u32 - 1));
    navi.check(0, 0);
    let size = head + sets.data.len() + navi.data.len() + parts.iter().map(|p| p.len()).sum::<usize>();
    // Something may follow in the frame.
    let size = (size + rng.from(0, 8)).next_multiple_of(4);
    w.set(size_at, 24, size - 1);
    w.check(0, 4);
    let mut all = [w.data, sets.data, navi.data, parts.concat()].concat();
    all.resize(size, 0);
    all
}

fn write_part(rng: &mut Rng, plan: &BandPlan, coded: &mut Coded2, count: usize, first: bool, upper: bool, parameter_bits: u32) -> Vec<u8> {
    let channels = plan.adaptive.len();
    let mut w = Writer::default();
    if first || !w.flag(rng.one_in(3)) {
        coded.same = w.flag(rng.one_in(3));
        coded.kinds.clear();
        for _ in 0..if coded.same { 1 } else { channels } {
            let rice = w.flag(!rng.one_in(4));
            let mut large = 0;
            if !coded.same && rice && w.flag(rng.one_in(3)) {
                large = rng.from(1, 14) as u32;
                w.put(parameter_bits, large - 1);
            }
            coded.kinds.push(Coding { rice, large, ..Coding::default() });
        }
        for (i, k) in coded.kinds.iter_mut().enumerate() {
            let mut parameter = || {
                let most = if rng.one_in(10) { 15 } else { 7 };
                let v = rng.from(0, most) as u32;
                w.put(parameter_bits, v);
                if !k.rice && v > 0 { v + 1 } else { v }
            };
            if first {
                k.first = parameter();
                k.firsts = if coded.same { *plan.adaptive.iter().max().unwrap() } else { plan.adaptive[i] };
            }
            k.rest = parameter();
        }
    }
    for ch in 0..channels {
        let k = &coded.kinds[if coded.same { 0 } else { ch }];
        let rest = count - k.firsts.min(count);
        if !k.rice {
            w.random(k.first as usize * (count - rest) + k.rest as usize * rest, rng);
            continue;
        }
        (rest..count).for_each(|_| w.rice(rng, k.first));
        let mut large = vec![false; rest];
        if k.large > 0 {
            let bits = count.ilog2();
            let n = rng.from(0, rest.min(8));
            w.put(bits, n as u32);
            for _ in 0..n {
                let at = rng.from(0, rest - 1);
                w.put(bits, at as u32);
                large[at] = true;
            }
        }
        for large in large {
            if large {
                w.random(k.large as usize, rng);
            } else {
                w.rice(rng, k.rest);
            }
        }
    }
    if first && upper {
        let bits = rng.from(1, 20) as u32;
        w.put(5, bits - 1);
        w.random(7 * bits as usize * channels, rng);
    }
    w.align(1);
    w.random(8 * rng.from(0, 2), rng);
    if plan.low_bytes > 0 {
        let start = w.len;
        w.random(plan.low_bits.iter().sum::<u32>() as usize * count, rng);
        w.align(1);
        while w.len < start + 8 * plan.low_bytes {
            w.put(8, 0);
        }
    }
    if w.data.is_empty() {
        w.put(8, 0);
    }
    w.data
}

/// A stream of `frames` frames. Some streams spread them over the packets.
fn lossless_stream(rng: &mut Rng, l: &Lossless, frames: usize) -> Vec<Vec<u8>> {
    let all: Vec<Vec<u8>> = (0..frames).map(|_| write_xll(rng, l)).collect();
    let smooth = rng.one_in(2);
    let data = all.concat();
    let (mut packets, mut from, mut begins) = (Vec::new(), 0, 0);
    for (n, f) in all.iter().enumerate() {
        let ends = begins + f.len();
        let next = all.get(n + 1).map_or(0, |f| f.len());
        // Whole words, of the next frame some but not all.
        let mut to = ends + if smooth && next > 8 { rng.from(0, next / 4 - 1) * 4 } else { 0 };
        if to == from {
            to += 4;
        }
        let (mut packet, mut parts) = (Vec::new(), Vec::new());
        if let Some(k) = &l.core {
            let goes_on = n > 0 && !rng.one_in(3);
            (packet, parts) = core_frame(rng, k, goes_on);
        }
        if l.other {
            parts.insert(0, (0x20, vec![0; 96]));
        }
        // Where this packet has a frame's beginning: its own, or else the next one's.
        let sync = if from <= begins { Some((begins - from, 0)) } else if to >= ends && to > from && ends < data.len() && to > ends { Some((ends - from, 1)) } else { None };
        parts.push((0x200, data[from..to].to_vec()));
        let full = n == 0 || rng.one_in(3);
        packet.extend(exss(rng, &parts, full, l.speakers, sync));
        packets.push(packet);
        (from, begins) = (to, ends);
    }
    packets
}

#[test]
fn random_lossless_as_ffmpeg() {
    round("lossless", 0..600, |rng, r| {
        let l = Lossless::random(rng);
        let packets = lossless_stream(rng, &l, 6);
        assert_eq!(compare(&packets, &format!("round {r}, {l:?}")), (6, 6));
    });
}

thread_local! {
    /// Take headers as they are, whatever their checks say.
    pub static CARELESS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Damage never makes it panic, go on for ever or give a wrong number of samples. Without the
/// headers' checks it gets everywhere.
#[test]
fn damaged_streams_are_survived() {
    let mut errors = 0;
    round("damage", 0..3000, |rng, r| {
        CARELESS.set(r % 2 == 1);
        let mut packets = if rng.one_in(4) {
            let k = Kind::random(rng);
            (0..3)
                .map(|n| {
                    let (mut f, o) = core_frame(rng, &k, n > 0);
                    if !o.is_empty() {
                        f.extend(exss(rng, &o, true, true, None));
                    }
                    f
                })
                .collect()
        } else {
            let l = Lossless::random(rng);
            lossless_stream(rng, &l, 4)
        };
        let mut d = Decoder::new();
        for (n, p) in packets.iter_mut().enumerate() {
            if n > 0 && rng.one_in(8) {
                p.truncate(rng.from(0, p.len()));
            } else if n > 0 {
                // Mostly in the headers, which lie at the beginning or behind the core.
                for _ in 0..rng.from(1, 4) {
                    let from = if rng.one_in(2) { p.windows(4).position(|w| w == 0x41a2_9547u32.to_be_bytes()).unwrap_or(0) } else { 0 };
                    let reach = rng.of(&[p.len() - from, 200.min(p.len() - from)]);
                    let at = from + rng.from(0, reach - 1);
                    p[at] ^= 1 << rng.from(0, 7);
                }
            }
            let mut out = Vec::new();
            match d.decode(p, &mut out) {
                Ok(g) => assert_eq!(out.len(), g.samples * d.format().unwrap().channels()),
                Err(_) => errors += 1,
            }
        }
        CARELESS.set(false);
    });
    assert!(errors > 100 || std::env::var("BARFOO_DTS_ROUND").is_ok());
}

/// The code for each kind of processor gives the same.
#[test]
fn all_versions_agree() {
    round("versions", 0..300, |rng, r| {
        let l = Lossless::random(rng);
        let packets = lossless_stream(rng, &l, 4);
        let all = [0, 1, u8::MAX].map(|most| {
            fast::MOST.set(most);
            let mut d = Decoder::new();
            let mut out = Vec::new();
            packets.iter().for_each(|p| assert!(d.decode(p, &mut out).unwrap().sound));
            fast::MOST.set(u8::MAX);
            out
        });
        assert!(all[0] == all[1] && all[0] == all[2], "round {r}, {l:?}");
    });
}

/// From any packet on a stream without a core comes out as it did from the beginning, as soon as
/// a frame starts, though its frames lie across the packets.
#[test]
fn begins_anywhere() {
    let mut late = 0;
    round("begin", 0..200, |rng, r| {
        let l = Lossless { core: None, sets: vec![(0x3f, 0x3f), (0x180, 3)], speakers: true, ..Lossless::random(rng) };
        let packets = lossless_stream(rng, &l, 6);
        let decode = |d: &mut Decoder, p: &[u8]| { let mut out = Vec::new(); d.decode(p, &mut out).map(|_| out) };
        let mut d = Decoder::new();
        let whole: Vec<_> = packets.iter().map(|p| decode(&mut d, p).unwrap()).collect();
        for from in 1..6 {

            d.reset();
            let mut begun = false;
            for n in from..6 {
                match decode(&mut d, &packets[n]) {
                    Ok(out) => {
                        assert!(out == whole[n], "round {r}: packet {n} from {from}");
                        begun = true;
                    }
                    Err(e) => {
                        assert!(!begun && n == from, "round {r}: packet {n} from {from}: {e}");
                        late += 1;
                    }
                }
            }
        }
    });
    assert!(late > 0);
}

/// A stream as discs have it, for tests of files: 7.1 beside a core of 5.1, at 48 or 96 kHz.
pub fn for_a_file(seed: u64, packets: usize) -> Vec<Vec<u8>> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ seed);
    let core = Kind { arrangement: 9, rate: 48_000, lfe: true, blocks: 16, extra: Extra::None, x96: false, outside: false };
    let double = seed % 2 == 0;
    let l = Lossless {
        core: Some(core),
        sets: vec![(0x3f, if seed == 3 { 0x3f } else { 0 }), (0x180, 3)],
        rate: if double { 96_000 } else { 48_000 },
        two_bands: seed % 4 == 0,
        pcm_bits: 24,
        storage_bits: 24,
        samples: 9 + double as u32,
        speakers: true,
        other: seed == 5,
    };
    lossless_stream(&mut rng, &l, packets)
}

/// A packet whose lossless part can't be read: what was kept of a frame isn't joined to a later one.
#[test]
fn frames_are_not_joined_over_a_gap() {
    round("kept", 0..300, |rng, _| {
        let l = Lossless::random(rng);
        let packets = lossless_stream(rng, &l, 6);
        let (mut whole, mut d) = (Decoder::new(), Decoder::new());
        for (n, packet) in packets.iter().enumerate() {
            let mut hurt = packet.clone();
            if n == 2 {
                // The extension substream's header, wherever it begins.
                let at = hurt.windows(4).rposition(|w| w == exss::SYNC.to_be_bytes()).unwrap();
                hurt[at + 6] ^= 1;
            }
            let (mut good, mut got) = (vec![], vec![]);
            whole.decode(packet, &mut good).unwrap();
            if d.decode(&hurt, &mut got).is_ok_and(|g| n > 2 && g.sound) {
                let far = got.iter().zip(&good).filter(|(a, b)| a.abs_diff(**b) > 1 << 24).count();
                assert!(far * 4 <= got.len(), "packet {n}: {far} of {}", got.len());
            }
        }
    });
}
