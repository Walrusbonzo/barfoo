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
    fn open(&self) -> Decoder {
        Decoder::open(self.0.to_str().unwrap()).unwrap().unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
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
    for flag in [super::DSD, super::HYBRID, super::FLOAT] {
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
    assert_eq!(super::stored_md5(file.0.to_str().unwrap()), Some((h.finalize(), 24)));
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
