use super::{Decoder, Encoder};
use std::fs::{self, File};
use std::path::PathBuf;

struct Fixture(PathBuf);
impl Fixture {
    fn new(name: &str) -> Self {
        Self(std::env::temp_dir().join(format!("barfoo-{name}-{}.wv", std::process::id())))
    }
    fn encode(&self, samples: &[i32], layout: &[i32], bits: u8, quality: usize) {
        let mask = layout.iter().fold(0, |m, &i| m | 1 << i);
        let mut encoder = Encoder::new(
            File::create(&self.0).unwrap(),
            layout,
            mask,
            bits,
            48000,
            quality,
        )
        .unwrap();
        for part in samples.chunks(997 * layout.len()) {
            encoder.write(part).unwrap();
        }
        encoder.finish().unwrap();
    }
    fn correction(&self) -> String {
        super::correction(self.0.to_str().unwrap())
    }
    /// At `kbps` for all channels, 48 kHz.
    fn hybrid(&self, samples: &[i32], layout: &[i32], bits: u8, quality: usize, kbps: u32, exact: bool) {
        let mask = layout.iter().fold(0, |m, &i| m | 1 << i);
        let _ = fs::remove_file(self.correction());
        let file = |name: &str| File::create(name).unwrap();
        let mut e = Encoder::new(file(self.0.to_str().unwrap()), layout, mask, bits, 48000, quality)
            .unwrap()
            .hybrid(kbps, exact.then(|| file(&self.correction())));
        for part in samples.chunks(997 * layout.len()) {
            e.write(part).unwrap();
        }
        e.finish().unwrap();
    }
    fn open(&self) -> Decoder {
        Decoder::open(self.0.to_str().unwrap()).unwrap().unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_file(self.correction());
    }
}

#[test]
fn reference_presets() {
    use md5::{Digest, Md5};
    // WavPack 5.9.0 --no-threads -i -m with Barfoo's WAVEFORMATEXTENSIBLE
    // input on stdin. Compare every byte, including the wrapper and checksums.
    let golden = [
        "e794916fb5be2ce7351f691f8b726be0",
        "ade63ae759f0848df070e205c53d2abb",
        "52287b0704728b6650294a67406940e1",
        "299a7307954514e59ba2b13f6fac36a3",
        "8917f5ab18cd14d7d3f004579860a269",
        "253b2f2efc135daf66a36f3e71b799de",
    ];
    let mut x = 1u32;
    let mut samples = Vec::new();
    for i in 0..52107 {
        for c in 0..2 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = if i < 400 {
                0
            } else if i < 38000 {
                i * (17 + c) % 30001 - 15000
            } else {
                (x >> 16) as i32 - 32768
            };
            samples.push(v << 16);
        }
    }
    let file = Fixture::new("wv-presets");
    for (q, expected) in golden.iter().enumerate() {
        file.encode(&samples, &[0, 1], 16, q);
        let digest = Md5::digest(fs::read(&file.0).unwrap());
        assert_eq!(format!("{digest:x}"), *expected, "preset {q}");
        let mut d = file.open();
        let mut got = Vec::new();
        while d.read().unwrap() {
            got.append(&mut d.data);
        }
        assert!(got == samples);
        d.seek(0.52125).unwrap();
        assert!(d.read().unwrap());
        assert_eq!(d.at(), 0.52125);
        assert!(d.data == samples[50040..50040 + d.data.len()]);
    }
}

#[test]
fn precision_and_channel_groups() {
    let file = Fixture::new("wv-precision");
    for (bits, layout) in [
        (8, &[2][..]),
        (16, &[0, 1]),
        (24, &[0, 1, 2, 3, 4, 5]),
        (32, &[0, 1]),
    ] {
        let mut samples = Vec::new();
        for i in 0..37000i32 {
            for &c in layout {
                let v = match i {
                    0..12000 => 0,
                    12000..24000 => i.wrapping_mul(123456789),
                    _ => i.wrapping_mul(987654321) ^ c,
                };
                samples.push((v >> (32 - bits)) << (32 - bits));
            }
        }
        file.encode(&samples, layout, bits, 1);
        let mut d = file.open();
        assert_eq!(d.fmt.chmap, layout);
        let mut got = Vec::new();
        while d.read().unwrap() {
            got.append(&mut d.data);
        }
        assert!(got == samples, "{bits} bits");
    }
}

#[test]
fn damage_and_fallback() {
    let file = Fixture::new("wv-damage");
    file.encode(&[0; 100], &[2], 16, 1);
    let mut bytes = fs::read(&file.0).unwrap();
    for flag in [super::FLOAT] {
        let mut copy = bytes.clone();
        copy[24..28].copy_from_slice(&flag.to_le_bytes());
        // The checksum is the block's last four bytes, after a field header of two.
        let end = super::le(&copy[4..8]) as usize + 8;
        let sum = super::sum_words(u32::MAX, &copy[..end - 6]);
        copy[end - 4..end].copy_from_slice(&sum.to_le_bytes());
        fs::write(&file.0, copy).unwrap();
        assert!(Decoder::open(file.0.to_str().unwrap()).unwrap().is_none());
    }
    // Hopeless from the first block on.
    bytes.truncate(60);
    fs::write(&file.0, bytes).unwrap();
    assert!(Decoder::open(file.0.to_str().unwrap()).is_err());
}

/// Everything a decoder gives, and whether it met damage.
fn all(d: &mut Decoder) -> (Vec<i32>, usize) {
    let mut got = Vec::new();
    while d.read().unwrap() {
        assert_eq!(d.at(), (got.len() / 2) as f64 / 48000.0);
        got.append(&mut d.data);
    }
    (got, d.damage().len())
}

#[test]
fn damage_is_silence_and_the_rest_keeps_its_time() {
    let samples: Vec<_> = (0..200_000i32).map(|x| (x.wrapping_mul(7919) & 0xfffff) << 8).collect();
    let file = Fixture::new("wv-lost");
    file.encode(&samples, &[0, 1], 24, 1);
    let whole = fs::read(&file.0).unwrap();
    assert_eq!(all(&mut file.open()), (samples.clone(), 0));
    let marks: Vec<_> = (0..whole.len() - 4).filter(|&i| &whole[i..i + 4] == b"wvpk").collect();
    let frames = 12_000 * 2;
    // A wrong byte in the audio, the block's length, its number, and its mark.
    for block in [0, 3] {
        for (at, bit) in [(900, 1), (5, 64), (4, 2), (17, 1), (0, 1)] {
            if (block, at) == (0, 0) {
                continue; // no longer a WavPack file by its first bytes
            }
            let mut bytes = whole.clone();
            bytes[marks[block] + at] ^= bit;
            fs::write(&file.0, &bytes).unwrap();
            let (got, damage) = all(&mut file.open());
            assert!(damage > 0, "block {block} byte {at}");
            let mut expected = samples.clone();
            expected[block * frames..(block + 1) * frames].fill(0);
            assert!(got == expected, "block {block} byte {at}");
        }
    }
    // A block cut out, and a file that ends early.
    let mut bytes = whole.clone();
    bytes.drain(marks[2]..marks[3]);
    fs::write(&file.0, &bytes).unwrap();
    let mut d = file.open();
    let (got, damage) = all(&mut d);
    assert!(damage == 1 && got.len() == samples.len() && got[3 * frames..] == samples[3 * frames..]);
    // Seeking into the gap.
    d.seek(2.5 * 12_000.0 / 48_000.0).unwrap();
    assert!(d.read().unwrap() && d.data.iter().all(|&v| v == 0));
    assert_eq!(d.data.len(), frames / 2);
    fs::write(&file.0, &whole[..marks[4] + 500]).unwrap();
    let (got, damage) = all(&mut file.open());
    assert!(damage == 1 && got == samples[..4 * frames]);
}

#[test]
fn seeking_is_exact_in_a_long_file() {
    let samples: Vec<_> = (0..3_000_000i32).map(|x| x.wrapping_mul(x) & !0xff).collect();
    let file = Fixture::new("wv-long");
    file.encode(&samples, &[0, 1], 24, 0);
    let mut d = file.open();
    for frame in [0, 1, 11_999, 12_000, 700_001, 1_499_999, 3, 1_234_567] {
        d.seek(frame as f64 / 48_000.0).unwrap();
        assert!(d.read().unwrap());
        assert_eq!(d.at(), frame as f64 / 48_000.0);
        assert!(d.data == samples[2 * frame..2 * frame + d.data.len()], "{frame}");
    }
    d.seek(1e6).unwrap();
    assert!(!d.read().unwrap());
    assert!(d.damage().is_empty());
}

/// Seeks into a block that turns out to be damaged: silence from there to its end, and then the
/// sound at its time, also when the block after it is shorter than what was to be left out.
#[test]
fn seeking_into_damage() {
    let samples: Vec<_> = (0..85_000i32).map(|x| (x.wrapping_mul(7919) & 0xfffff) << 8).collect();
    let file = Fixture::new("wv-seek-lost");
    file.encode(&samples, &[0, 1], 24, 1);
    let mut bytes = fs::read(&file.0).unwrap();
    let marks: Vec<_> = (0..bytes.len() - 4).filter(|&i| &bytes[i..i + 4] == b"wvpk").collect();
    // Three whole blocks, a short one, and the one with the MD5.
    assert_eq!(marks.len(), 5);
    bytes[marks[2] + 900] ^= 1;
    fs::write(&file.0, &bytes).unwrap();
    for frame in [24_000, 29_000, 35_000, 35_999, 36_000] {
        let mut d = file.open();
        d.seek(frame as f64 / 48_000.0).unwrap();
        let mut got = Vec::new();
        while d.read().unwrap() {
            assert_eq!(d.at(), (frame + got.len() / 2) as f64 / 48_000.0, "{frame}");
            got.append(&mut d.data);
        }
        let mut expected = samples[2 * frame..].to_vec();
        expected[..2 * (36_000 - frame)].fill(0);
        assert!(got == expected, "{frame}");
    }
}

#[test]
fn channels_without_speakers() {
    let samples: Vec<_> = (0..90_000i32).map(|x| x.wrapping_mul(1 << 20)).collect();
    let file = Fixture::new("wv-unnamed");
    let mut e = Encoder::new(File::create(&file.0).unwrap(), &[-1, -1, -1], 0, 16, 48000, 1).unwrap();
    let samples: Vec<_> = samples.iter().map(|v| v & !0xffff).collect();
    e.write(&samples).unwrap();
    e.finish().unwrap();
    let mut d = file.open();
    assert_eq!(d.fmt.chmap, [-1, -1, -1]);
    let mut got = Vec::new();
    while d.read().unwrap() {
        got.append(&mut d.data);
    }
    assert!(got == samples);
    crate::decode::init();
    let t = crate::decode::probe_file(file.0.to_str().unwrap()).unwrap().remove(0);
    assert_eq!((t.codec.as_str(), t.channels, t.rate), ("wavpack", 3, 48000));
}

#[test]
fn the_stored_md5_is_that_of_the_samples() {
    let samples: Vec<_> = (0..50_000i32).map(|x| x.wrapping_mul(77_777) << 8).collect();
    let file = Fixture::new("wv-md5");
    file.encode(&samples, &[0, 1], 24, 2);
    let mut h = crate::flac::Md5::new();
    for v in &samples {
        h.update(&v.to_le_bytes()[1..]);
    }
    let stored = super::stored_md5(file.0.to_str().unwrap()).unwrap();
    assert_eq!((stored.md5, stored.order), (h.finalize(), super::Order::Pcm(24)));
}

#[test]
fn playback_and_seek_through_barfoo() {
    crate::decode::init();
    let file = Fixture::new("wv-playback");
    let samples: Vec<_> = (0..100_000i32)
        .map(|x| x.wrapping_mul(1234567) & !255)
        .collect();
    file.encode(&samples, &[0, 1], 24, 1);
    let track = crate::track::Track {
        path: file.0.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut stream = crate::decode::Stream::open(&track, &[]).unwrap();
    assert_eq!(stream.codec(), "wavpack");
    for start in [0, 23567, 50000, 101] {
        if start != 0 {
            stream.seek(start as f64 / 48000.).unwrap();
        }
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().unwrap() {
            got.extend(chunk.data);
        }
        assert!(got == samples[2 * start..]);
    }
}

#[test]
fn reference_32bit_very_high() {
    use md5::{Digest, Md5};
    // WavPack 5.9.0 --no-threads -i -m -hh. Every block must retrain,
    // preserving the extended bits and the non-extra mode header.
    let mut x = 1u32;
    let samples: Vec<_> = (0..52_107 * 2)
        .map(|_| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            x as i32
        })
        .collect();
    let file = Fixture::new("wv-full32");
    file.encode(&samples, &[0, 1], 32, 3);
    let digest = Md5::digest(fs::read(&file.0).unwrap());
    assert_eq!(format!("{digest:x}"), "57e4d61a318c5f19bbd5377b9d18ab51");
}

#[test]
fn bit_writer_boundaries_and_padding() {
    for prefix in 0..32u32 {
        for width in 0..=32u32 {
            let mut writer = super::words::Writer::default();
            writer.put(0, prefix);
            writer.put(0xa5c37e29, width);
            let used = prefix + width;
            let value = (0xa5c37e29u64 & ((1 << width) - 1)) << prefix;
            let expected = (value | (u64::MAX << used)).to_le_bytes();
            assert_eq!(writer.finish(), &expected[..used.div_ceil(16) as usize * 2]);
        }
    }
}

#[test]
fn checksums_by_eights_match_the_plain_ones() {
    let mut x = 7u32;
    let frames: Vec<[i32; 2]> = (0..70)
        .map(|_| {
            [(); 2].map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                x as i32
            })
        })
        .collect();
    for n in 0..frames.len() {
        let stereo = super::sum3(u32::MAX, frames[..n].iter().flatten().map(|&v| v as u32));
        assert_eq!(super::sum_frames::<2>(u32::MAX, &frames[..n]), stereo);
        let mono = super::sum3(u32::MAX, frames[..n].iter().map(|v| v[0] as u32));
        assert_eq!(super::sum_frames::<1>(u32::MAX, &frames[..n]), mono);
    }
}

/// Something like music as DSD: a slow wave through a one-bit modulator, `ch` channels in turn.
fn dsd(len: usize, ch: usize) -> Vec<u8> {
    let mut x = 1u32;
    let mut state = vec![[0i64; 3]; ch];
    let mut out = Vec::with_capacity(len * ch);
    for _ in 0..len {
        for (c, s) in state.iter_mut().enumerate() {
            let mut byte = 0;
            for _ in 0..8 {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                // A resonator by integers only, so that every machine makes the same.
                s[0] += s[1] >> 9;
                s[1] -= (s[0] >> 9) + if s[0] == 0 && s[1] == 0 { 200_000 + c as i64 } else { 0 };
                let bit = s[2] + s[0] + (x >> 20) as i64 >= 0;
                s[2] += s[0] - if bit { 1 << 20 } else { -(1 << 20) };
                byte = byte << 1 | bit as u8;
            }
            out.push(byte);
        }
    }
    out
}

fn encode_dsd(file: &Fixture, data: &[u8], layout: &[i32], rate: u32, high: bool) {
    let mask = layout.iter().fold(0, |m, &i| m | 1 << i);
    let mut e = super::DsdEncoder::new(File::create(&file.0).unwrap(), layout, mask, rate, high).unwrap();
    for part in data.chunks(4099 * layout.len()) {
        e.write(part).unwrap();
    }
    e.finish().unwrap();
}

fn all_dsd(d: &mut Decoder) -> Vec<u8> {
    let mut got = Vec::new();
    while d.read().unwrap() {
        assert_eq!(d.at(), (got.len() / d.fmt.channels as usize) as f64 / d.fmt.rate as f64);
        got.append(&mut d.dsd);
    }
    got
}

#[test]
fn dsd_comes_back_as_it_was() {
    let file = Fixture::new("wv-dsd");
    let noise = |n: u32| (0..n).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect::<Vec<_>>();
    let one = dsd(100_000, 1);
    let same: Vec<u8> = one.iter().flat_map(|&b| [b, b]).collect();
    // Lengths about each change of the fast mode's tables, too short ones, and an odd one.
    let mut cases: Vec<(Vec<u8>, &[i32], u32)> = [1, 139, 140, 279, 280, 861, 2499, 2500, 6999, 7001, 14_000, 66_151]
        .map(|n| (dsd(n, 2), &[0, 1][..], 352_800))
        .into();
    cases.push((one, &[2], 352_800));
    cases.push((same, &[0, 1], 352_800));
    cases.push((dsd(90_000, 6), &[0, 1, 2, 3, 4, 5], 352_800));
    cases.push((dsd(90_000, 5), &[0, 1, 2, 4, 5], 705_600));
    cases.push((dsd(90_000, 2), &[0, 1], 384_000));
    // A rate that is none of WavPack's own, and bytes that can't be made smaller.
    cases.push((noise(200_000), &[0, 1], 350_003));
    cases.push((vec![0x69; 200_000], &[0, 1], 352_800));
    for (data, layout, rate) in &cases {
        for high in [false, true] {
            let what = format!("{} bytes, {} channels, high {high}", data.len(), layout.len());
            encode_dsd(&file, data, layout, *rate, high);
            let mut d = file.open();
            assert!(d.is_dsd, "{what}");
            assert_eq!((d.fmt.rate, d.fmt.bits, &d.fmt.chmap[..]), (*rate, 1, *layout), "{what}");
            assert_eq!(d.frames(), Some((data.len() / layout.len()) as u64));
            assert!(all_dsd(&mut d) == *data, "{what}");
            assert!(d.damage().is_empty());
            let stored = super::stored_md5(file.0.to_str().unwrap()).unwrap();
            let mut h = crate::flac::Md5::new();
            h.update(data);
            assert_eq!((stored.md5, stored.order), (h.finalize(), super::Order::Dff));
        }
    }
}

#[test]
fn reference_dsd() {
    use md5::{Digest, Md5};
    // WavPack 5.9.0 --no-threads -m, without and with -h, of the same audio in a DFF. Its files
    // are the same but for the length, which it has in every block when it knows it.
    let golden = [
        ["d520d0d74f0c0c360dd23935501ca7bc", "1c99695718bd4e32aea6fcef80c044c5"],
        ["808e59cdce7341937a82baa5d35bda57", "a163be7fe6d5582d0e7e4fb4cdc5ecc6"],
        ["084d14a3be27274afea7e51eb5b238e2", "cca03f85812e82067828ce8a28ba6d51"],
        ["02b07f950ab89160890dba6801d2a4f8", "d6ea93dca26b75c3484ba965f08dfbd7"],
    ];
    let file = Fixture::new("wv-dsd-reference");
    // Noise in the middle, which can't be made smaller: the high mode gives up inside a block, and
    // goes on in the next from where it was.
    let mut noisy = dsd(150_001, 2);
    let mut x = 9u32;
    for b in &mut noisy[60_000..200_000] {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (x >> 24) as u8;
    }
    for ((data, layout), golden) in [(dsd(150_001, 2), &[0, 1][..]), (noisy, &[0, 1]), (dsd(150_000, 1), &[2]), (dsd(100_000, 6), &[0, 1, 2, 3, 4, 5])].into_iter().zip(golden) {
        for (high, golden) in [false, true].into_iter().zip(golden) {
            encode_dsd(&file, &data, layout, 352_800, high);
            let bytes = fs::read(&file.0).unwrap();
            assert_eq!(format!("{:x}", Md5::digest(bytes)), golden, "{} channels, high {high}", layout.len());
        }
    }
}

#[test]
fn damaged_dsd_is_silence_and_the_rest_keeps_its_time() {
    let file = Fixture::new("wv-dsd-lost");
    let data = dsd(200_000, 2);
    for (high, frames) in [(false, 44_100), (true, 22_050)] {
        encode_dsd(&file, &data, &[0, 1], 352_800, high);
        let whole = fs::read(&file.0).unwrap();
        let marks: Vec<_> = (0..whole.len() - 4).filter(|&i| &whole[i..i + 4] == b"wvpk").collect();
        for (at, bit) in [(900, 1), (60, 8), (5, 64), (0, 1)] {
            let mut bytes = whole.clone();
            bytes[marks[2] + at] ^= bit;
            fs::write(&file.0, &bytes).unwrap();
            let mut d = file.open();
            let got = all_dsd(&mut d);
            assert!(!d.damage().is_empty());
            let mut expected = data.clone();
            expected[2 * frames * 2..3 * frames * 2].fill(super::DSD_SILENCE);
            assert!(got == expected, "high {high}, byte {at}");
        }
    }
}

/// Damage that the block's own checksum doesn't tell of mustn't stop the program.
#[test]
fn damaged_dsd_fields_are_errors() {
    let data = dsd(20_000, 2);
    let mut x = 5u32;
    for high in [false, true] {
        let mut field = Vec::new();
        let crc = super::dsd::Packer::default().pack(&data, 2, 2, high, &mut field);
        let mut out = vec![0; data.len()];
        assert!(super::dsd::read(&field, &mut out, 2).unwrap() == crc && out == data);
        for _ in 0..300 {
            let mut bad = field.clone();
            for _ in 0..3 {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                // Half of them near the start, where the tables are.
                let to = if x & 1 == 0 { 64 } else { bad.len() };
                bad[(x >> 8) as usize % to] ^= (x >> 1) as u8 | 1;
            }
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            if x >> 30 == 0 {
                bad.truncate((x >> 4) as usize % field.len());
            }
            if let Ok(sum) = super::dsd::read(&bad, &mut out, 2) {
                assert!(sum != crc || out == data);
            }
        }
    }
}

#[test]
fn dsd_playback_and_seek_through_barfoo() {
    crate::decode::init();
    let file = Fixture::new("wv-dsd-playback");
    encode_dsd(&file, &dsd(400_000, 2), &[0, 1], 352_800, false);
    let track = crate::track::Track { path: file.0.to_string_lossy().into_owned(), ..Default::default() };
    let rest = |stream: &mut crate::decode::Stream| {
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().unwrap() {
            got.extend(chunk.data);
        }
        got
    };
    let mut stream = crate::decode::Stream::open(&track, &[]).unwrap();
    let rate = stream.fmt().rate as usize;
    let whole = rest(&mut stream);
    assert_eq!(whole.len() / 2, (400_000 * rate as u64 / 352_800) as usize);
    for start in [30_000, 100_001, 5_000, 190_000] {
        stream.seek(start as f64 / rate as f64).unwrap();
        let got = rest(&mut stream);
        let from = &whole[2 * start..];
        assert_eq!(got.len(), from.len());
        // The filters have settled: at most the last bit of 24 differs.
        let most = got.iter().zip(from).map(|(a, b)| (a >> 8).abs_diff(b >> 8)).max();
        assert!(most <= Some(1), "{start}: {most:?}");
    }
}

/// Any number of threads plays the same, from the start and after a seek.
#[test]
fn dsd_threads_change_nothing() {
    crate::decode::init();
    let file = Fixture::new("wv-dsd-threads");
    for (order, high) in [(&[0, 1][..], false), (&[0, 1], true), (&[0, 1, 2, 3, 4, 5], true)] {
        encode_dsd(&file, &dsd(900_000, order.len()), order, 352_800, high);
        let play = |threads: usize| {
            let mut d = crate::decode::Decoder::open(file.0.to_str().unwrap(), 0).unwrap();
            d.spread(threads);
            let mut got = Vec::new();
            for from in [None, Some(1.2), Some(0.3)] {
                if let Some(secs) = from {
                    d.seek(secs).unwrap();
                }
                while let Some(chunk) = d.next().unwrap() {
                    got.extend(chunk.data);
                }
            }
            got
        };
        let one = play(1);
        assert!(one.iter().any(|v| *v != 0));
        for threads in 2..=5 {
            assert!(play(threads) == one, "{} channels, {threads} threads", order.len());
        }
    }
}

/// Every way there is to decode and encode gives the same.
#[test]
fn dsd_together_as_one_by_one() {
    use super::dsd::{read, read_together, together, Packer};
    for n in [1, 2] {
        // Blocks of several lengths, some of noise in part, the last not as long as the others.
        let data = dsd(150_000, n);
        let mut x = 3u32;
        for high in [false, true] {
            let mut p = Packer::default();
            let mut blocks = Vec::new();
            for (i, d) in data.chunks(20_011 * n).enumerate() {
                let mut d = d.to_vec();
                if i % 3 == 1 {
                    for b in &mut d[..6_000] {
                        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                        *b = (x >> 24) as u8;
                    }
                }
                let mut out = Vec::new();
                let crc = p.pack(&d, n, 2, high, &mut out);
                blocks.push((d, out, crc));
            }
            blocks.retain(|b| b.1[1] == if high { 3 } else { 1 });
            assert!(blocks.len() >= if high { 6 } else { 4 });
            for (d, field, crc) in &blocks {
                let mut out = vec![0; d.len()];
                assert_eq!(read(field, &mut out, n).unwrap(), *crc);
                assert!(out == *d);
            }
            for count in 2..=together(&blocks[0].1, n) {
                for group in blocks.windows(count) {
                    let fields: Vec<_> = group.iter().map(|b| (&b.1[..], b.0.len())).collect();
                    let Some(got) = read_together(&fields, n, &mut Default::default()) else {
                        assert!(high && count < 6);
                        continue;
                    };
                    assert_eq!(got.len(), count);
                    for (got, b) in got.iter().zip(group) {
                        assert!(got.0 == b.0 && got.1 == b.2, "{n} channels, high {high}, {count} blocks");
                    }
                }
            }
        }
    }
}

/// The same on a CPU with AVX2 but no AVX-512.
#[cfg(target_arch = "x86_64")]
#[test]
fn dsd_together_without_avx512() {
    super::dsd::tests_narrow(true);
    dsd_together_as_one_by_one();
    dsd_damaged_together_as_one_by_one();
    super::dsd::tests_narrow(false);
}

/// Damaged blocks decoded together give what each gives by itself, or nothing.
#[test]
fn dsd_damaged_together_as_one_by_one() {
    use super::dsd::{read, read_together, together, Packer};
    let mut x = 7u32;
    let mut random = move |below: usize| {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        (x >> 8) as usize % below
    };
    for n in [1, 2] {
        let data = dsd(48_000, n);
        for high in [false, true] {
            let mut p = Packer::default();
            let whole: Vec<_> = data
                .chunks_exact(6_000 * n)
                .map(|d| {
                    let mut out = Vec::new();
                    p.pack(d, n, 2, high, &mut out);
                    out
                })
                .collect();
            assert!(whole.iter().all(|b| b[1] == if high { 3 } else { 1 }));
            let count = together(&whole[0], n).min(whole.len());
            let mut same = 0;
            for _ in 0..60 {
                let mut blocks = whole[..count].to_vec();
                for b in &mut blocks {
                    match random(4) {
                        0 => b.truncate(b.len() - random(b.len() / 2)),
                        1 => {
                            let at = b.len() / 4 + random(b.len() / 2);
                            b[at] ^= 1 << random(8);
                        }
                        _ => {}
                    }
                }
                let fields: Vec<_> = blocks.iter().map(|b| (&b[..], 6_000 * n)).collect();
                let Some(got) = read_together(&fields, n, &mut Default::default()) else { continue };
                same += 1;
                for (got, b) in got.iter().zip(&blocks) {
                    let mut out = vec![0; 6_000 * n];
                    let crc = read(b, &mut out, n).expect("damage that was found alone wasn't together");
                    assert!(got.0 == out && got.1 == crc, "{n} channels, high {high}");
                }
            }
            assert!(same > 0);
        }
    }
}

/// The encoder's vectors and its loops stop at the same byte, with the same state.
#[test]
fn dsd_encoders_agree() {
    super::dsd::tests_agree(&dsd(60_000, 2));
}

/// Tones that come and go over some noise, with silence, and both channels alike for a while.
fn music(frames: usize, channels: usize, bits: u8) -> Vec<i32> {
    let mut x = 1u32;
    // Whole numbers only, so that they are the same everywhere.
    let wave = |i: usize, period: i64| {
        let at = i as i64 % period * 4 - 2 * period;
        (2 * at.abs() - 2 * period) * 4096 / period
    };
    let mut out = Vec::new();
    for i in 0..frames {
        for c in 0..channels {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            let c = if (30_000..40_000).contains(&i) { 0 } else { c };
            let loud = 1 + (i / 700 % 13) as i64;
            let noise = if c == 0 && (30_000..40_000).contains(&i) { 0 } else { (x >> 20) as i64 - 2048 };
            let v = wave(i, 440 + 7 * c as i64) * 3 + wave(i, 53) * loud / 6 + wave(i + c, 11) / 5 + noise * loud / 9;
            let v = if (20_000..24_000).contains(&i) { 0 } else { v };
            out.push(((v << 16) as i32) >> (32 - bits) << (32 - bits));
        }
    }
    out
}

/// What barfoo's hybrid files are is what WavPack 5.9.0 makes of the same samples with
/// `-b320 -c` and the mode's letters, but for the total length that it writes into every block.
#[test]
fn reference_hybrid() {
    use md5::{Digest, Md5};
    let golden = [
        ["18af3cea458b7b6b25232bb603dc459c", "cc2346401aaf97f260580a2afe3f2433"],
        ["a908881e34acac31fe6a8c288daf710a", "011e653f5f6691b861500d96db5839a0"],
        ["6f1e3b7d7a598e8bd2555e12febdf0b6", "ec8f0b02076e916592726c9b70626ea2"],
        ["430e581f79892cdefdb7bc2262cca336", "e5733fb1385f0a72655d5d8afe3cd83e"],
        ["ef72f0ad7bcd393e10188bd37c55c71b", "8addb1ddccbd667f2164f1a4b996b3ec"],
        ["6ce11e81c83a09b471165417c1a58479", "5bd8bd2541d68d2637094b70737ee749"],
    ];
    let samples = music(60_000, 2, 16);
    let file = Fixture::new("wv-hybrid");
    for (q, expected) in golden.iter().enumerate() {
        file.hybrid(&samples, &[0, 1], 16, q, 320, true);
        let sums = [file.0.to_str().unwrap(), &file.correction()].map(|f| format!("{:x}", Md5::digest(fs::read(f).unwrap())));
        assert_eq!(sums, *expected, "preset {q}");
    }
}

#[test]
fn hybrid_files_come_back() {
    let file = Fixture::new("wv-hybrid-back");
    for (bits, layout, kbps) in [(8, &[2][..], 100), (16, &[0, 1], 200), (24, &[0, 1, 2, 3, 4, 5], 900), (32, &[0, 1], 500)] {
        for quality in [1, 4] {
            let samples = music(45_000, layout.len(), bits);
            let read = || {
                let mut d = file.open();
                let mut got = Vec::new();
                while d.read().unwrap() {
                    got.append(&mut d.data);
                }
                assert!(d.damage().is_empty());
                (got, d.is_lossless())
            };
            file.hybrid(&samples, layout, bits, quality, kbps, true);
            assert!(read() == (samples.clone(), true), "{bits} bits, quality {quality}");
            assert!(super::stored_md5(file.0.to_str().unwrap()).is_some());
            let both = [file.0.to_str().unwrap(), &file.correction()].map(|f| fs::metadata(f).unwrap().len());
            assert!(both[0] < both[1] * 6 && both[0] < samples.len() as u64 * bits as u64 / 8 / 2);
            // Without its corrections it is about the same.
            fs::remove_file(file.correction()).unwrap();
            let about = |(got, lossless): (Vec<i32>, bool)| {
                assert!(!lossless && got.len() == samples.len() && got != samples);
                let size = |v: f64| v * v;
                let noise: f64 = got.iter().zip(&samples).map(|(a, b)| size(*a as f64 - *b as f64)).sum();
                let sound: f64 = samples.iter().map(|&v| size(v as f64)).sum();
                assert!(noise * 100.0 < sound, "{bits} bits, quality {quality}: {}", noise / sound);
            };
            about(read());
            assert!(super::stored_md5(file.0.to_str().unwrap()).is_none());
            // And so is a file made without them.
            file.hybrid(&samples, layout, bits, quality, kbps, false);
            about(read());
        }
    }
}

/// Where the correction file is damaged or has a block missing the sound is still there, and the
/// rest stays lossless. One that is another file's is left alone.
#[test]
fn damaged_corrections() {
    let samples = music(200_000, 2, 24);
    let file = Fixture::new("wv-hybrid-lost");
    file.hybrid(&samples, &[0, 1], 24, 1, 400, true);
    let whole = fs::read(file.correction()).unwrap();
    let marks: Vec<_> = (0..whole.len() - 4).filter(|&i| &whole[i..i + 4] == b"wvpk").collect();
    let number = |i: usize| super::le(&whole[marks[i] + 16..][..4]) as usize;
    let lost = marks.len() / 2;
    let near = |bytes: Vec<u8>, what: &str| {
        fs::write(file.correction(), bytes).unwrap();
        let mut d = file.open();
        assert!(d.is_lossless());
        let (got, damage) = all(&mut d);
        assert_eq!(damage, 1, "{what}");
        let (from, to) = (2 * number(lost), 2 * number(lost + 1));
        assert!(got.len() == samples.len() && got[..from] == samples[..from] && got[to..] == samples[to..], "{what}");
        assert!(got[from..to] != samples[from..to] && got[from..to].iter().zip(&samples[from..to]).all(|(a, b)| (*a as i64 - *b as i64).abs() < 1 << 28), "{what}");
    };
    let mut bytes = whole.clone();
    bytes[marks[lost] + 100] ^= 1;
    near(bytes, "a wrong byte");
    let mut bytes = whole.clone();
    bytes[marks[lost] + 1] ^= 1;
    near(bytes, "no mark");
    let mut bytes = whole.clone();
    bytes.drain(marks[lost]..marks[lost + 1]);
    near(bytes, "a block cut out");
    // Seeks go to the same place in both.
    fs::write(file.correction(), &whole).unwrap();
    let mut d = file.open();
    for frame in [150_001, 3, 77_777, 199_999, 100_000] {
        d.seek(frame as f64 / 48_000.0).unwrap();
        assert!(d.read().unwrap() && d.data == samples[2 * frame..2 * frame + d.data.len()], "{frame}");
    }
    assert!(d.damage().is_empty());
    // Another's.
    let other = Fixture::new("wv-hybrid-other");
    other.hybrid(&music(60_000, 2, 24).split_off(80_000), &[0, 1], 24, 1, 400, true);
    fs::copy(other.correction(), file.correction()).unwrap();
    let mut d = file.open();
    assert!(!d.is_lossless() && all(&mut d).1 == 0);
}

/// A file as WavPack makes it with `-b3 -cc -h`: predictors that take one channel from the other's
/// sample of the same time, which barfoo doesn't use for hybrid files.
#[test]
fn channels_from_each_other() {
    let file = Fixture::new("wv-hybrid-cross");
    fs::write(&file.0, include_bytes!("testdata/cross.wv")).unwrap();
    fs::write(file.correction(), include_bytes!("testdata/cross.wvc")).unwrap();
    let mut d = file.open();
    assert!(d.read().unwrap() && d.damage().is_empty() && d.is_lossless());
    let mut h = crate::flac::Md5::new();
    d.data.iter().for_each(|v| h.update(&v.to_le_bytes()[2..]));
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!((d.data.len(), hex.as_str()), (1400, "ae283ec29a69f758e51a3921dea19117"));
}

/// `Pass::chain` does as one predictor after the other in the plain loops: every term and number of channels,
/// numbers from quiet to far too large, and lengths that no vectors fit.
#[test]
fn chains_as_one_by_one() {
    use super::predict::Pass;
    let mut x = 9u32;
    let mut random = move |below: u32| {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        (x >> 8) % below
    };
    for round in 0..3000 {
        let n = 1 + random(2) as usize;
        let terms: Vec<i32> = (0..1 + random(5)).map(|_| [17, 18, 1, 2, 3, 4, 5, 6, 7, 8, -1, -2, -3][random(if n == 2 { 13 } else { 10 }) as usize]).collect();
        let codes: Vec<u8> = terms.iter().map(|t| (t + 5) as u8 | (random(8) << 5) as u8).collect();
        let weights: Vec<u8> = (0..n * terms.len()).map(|_| random(256) as u8).collect();
        let bits = 1 + random(if round % 4 == 0 { 31 } else { 23 });
        // A history of its own, not all of it small.
        let count: usize = terms.iter().map(|&t| n * super::wave::reach(t)).sum();
        let history: Vec<u8> = (0..count).flat_map(|_| ((random(bits.min(20) * 256) as i32 - random(2) as i32 * 128) as i16).to_le_bytes()).collect();
        let mut a = Pass::parse(n, &codes, &weights, &history).unwrap();
        let mut b = a.clone();
        // Several batches, of which all but the last are whole.
        for len in [2048, 8 * (1 + random(20) as usize), random(300) as usize] {
            let mut frames: Vec<[i32; 2]> = (0..len)
                .map(|i| std::array::from_fn(|c| if c >= n || i % 97 < 5 { 0 } else { (random(1 << 24) as i32 - (1 << 23)) >> (24 - bits.min(24)) << bits.saturating_sub(24) }))
                .collect();
            let mut want = frames.clone();
            Pass::chain::<false>(&mut a, &mut frames, n, None);
            for p in &mut b {
                p.process::<false>(&mut want, n, 0);
            }
            assert!(frames == want, "round {round}: {n} channels, terms {terms:?}, {bits} bits, {len} frames");
            for (a, b) in a.iter().zip(&b) {
                assert_eq!(a.weights(), b.weights(), "round {round}, term {}", a.term());
            }
        }
    }
}
