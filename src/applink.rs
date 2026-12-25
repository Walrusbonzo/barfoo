//! Playing through the Android app (AudioSink.kt), which has what a program without Java can't reach: an
//! AudioTrack of its own to an HDMI device, past Android's mixer, with more than two channels or with
//! an IEC 61937 bitstream.
//!
//! The app listens on a local socket, named in BARFOO_SINK. There is a connection for each output opened.
//! Every message has an answer, so that no sound waits in the socket: a pause works at once.
//!   - to the app: a letter, the length of what follows (u32, little-endian), and that;
//!   - `C` (what is connected) and `O` (open) are answered by a length and JSON, all others by a status
//!     (i32, negative for an error) and how many frames are still to be heard (i64).

use crate::decode::PcmFormat;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// What of a frame goes to each channel of the device.
#[derive(Clone, Debug, PartialEq)]
pub enum Route {
    /// One of the source's channels, or silence.
    Places(Vec<Option<usize>>),
    /// The weight of each of the source's channels.
    Mix(Vec<Vec<f64>>),
}

/// A way to play a format: Android's channel mask, whose channels come in the order of its bits.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub mask: u32,
    pub route: Route,
}

/// The app's bit for one of FFmpeg's channels.
fn bit(id: i32) -> u32 {
    1 << (id + 2)
}
const FIVE_ONE: [i32; 6] = [0, 1, 2, 3, 4, 5];
const SEVEN_ONE: [i32; 8] = [0, 1, 2, 3, 4, 5, 9, 10];

/// How the channels `chmap` can be played, best first: as they are, with silence for more speakers, and
/// last folded into fewer.
pub fn layouts(channels: usize, chmap: &[i32]) -> Vec<Layout> {
    let named = chmap.len() == channels && chmap.iter().enumerate().all(|(i, c)| (0..18).contains(c) && !chmap[..i].contains(c));
    // Channels without names take the usual places.
    let ids: Vec<i32> = if named { chmap.to_vec() } else { SEVEN_ONE.iter().copied().take(channels).collect() };
    if channels == 1 {
        let one = |mask, n| Layout { mask, route: Route::Places(vec![Some(0); n]) };
        return vec![one(bit(0), 1), one(bit(0) | bit(1), 2)];
    }
    let mut all: Vec<Layout> = Vec::new();
    let mut add = |l: Layout| {
        if !all.iter().any(|a| a.mask == l.mask) {
            all.push(l);
        }
    };
    // The speakers `to` with each its channel of the same name.
    let places = |ids: &[i32], to: &[i32]| Layout {
        mask: to.iter().map(|&c| bit(c)).sum(),
        route: Route::Places(to.iter().map(|c| ids.iter().position(|i| i == c)).collect()),
    };
    let sorted = |ids: &[i32]| {
        let mut s = ids.to_vec();
        s.sort_unstable();
        s
    };
    // Surrounds are called back or side, and Android's 5.1 has them at the back.
    let usual: Vec<i32> = if ids.contains(&4) || ids.contains(&5) {
        ids.clone()
    } else {
        ids.iter().map(|&c| match c { 9 => 4, 10 => 5, c => c }).collect()
    };
    for ids in [&usual, &ids] {
        let as_is = places(ids, &sorted(ids));
        // Two speakers above are at the sides in Android's names (the bits after the last used here).
        if ids.contains(&12) && ids.contains(&14) && !ids.iter().any(|c| (15..18).contains(c)) && ids.iter().max() == Some(&14) {
            add(Layout { mask: as_is.mask - bit(12) - bit(14) + (3 << 20), route: as_is.route.clone() });
        }
        add(as_is);
    }
    if channels > 2 {
        for to in [&FIVE_ONE[..], &SEVEN_ONE] {
            if usual.iter().all(|c| to.contains(c)) {
                add(places(&usual, to));
            }
        }
        for to in [&SEVEN_ONE[..], &FIVE_ONE, &[0, 1]] {
            if to.len() < channels {
                add(Layout { mask: to.iter().map(|&c| bit(c)).sum(), route: Route::Mix(crate::convert::matrix(&ids, to)) });
            }
        }
    }
    all
}

/// Samples as the device takes them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Samples {
    S16,
    S24,
    S32,
    Float,
}

impl Samples {
    pub fn bytes(self) -> usize {
        match self {
            Samples::S16 => 2,
            Samples::S24 => 3,
            _ => 4,
        }
    }
    #[inline(always)]
    pub fn put(self, buf: &mut Vec<u8>, s: i32) {
        match self {
            Samples::S16 => buf.extend_from_slice(&((s >> 16) as i16).to_le_bytes()),
            Samples::S24 => buf.extend_from_slice(&s.to_le_bytes()[1..]),
            Samples::S32 => buf.extend_from_slice(&s.to_le_bytes()),
            // 24 bits whole, and never up to 1.
            Samples::Float => buf.extend_from_slice(&((s >> 8) as f32 / 8388608.0).to_le_bytes()),
        }
    }
}

/// Lays the frames of `samples` out for the device.
pub fn pack(buf: &mut Vec<u8>, samples: &[i32], channels: usize, route: &Route, to: Samples) {
    buf.clear();
    for frame in samples.chunks_exact(channels) {
        match route {
            Route::Places(from) => from.iter().for_each(|c| to.put(buf, c.map_or(0, |c| frame[c]))),
            Route::Mix(rows) => {
                for row in rows {
                    let v: f64 = row.iter().zip(frame).map(|(w, &s)| w * s as f64).sum();
                    to.put(buf, v.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32);
                }
            }
        }
    }
}

/// What is connected.
#[derive(Debug, Default)]
pub struct Sink {
    pub name: String,
    pub channels: u32,
    /// The bitstreams it takes.
    pub codecs: Vec<String>,
}

fn connect() -> Result<Option<UnixStream>> {
    let Some(name) = std::env::var_os("BARFOO_SINK") else { return Ok(None) };
    #[cfg(target_os = "android")]
    use std::os::android::net::SocketAddrExt;
    #[cfg(target_os = "linux")]
    use std::os::linux::net::SocketAddrExt;
    let at = std::os::unix::net::SocketAddr::from_abstract_name(name.as_encoded_bytes())?;
    let s = UnixStream::connect_addr(&at).context("the app doesn't answer")?;
    // More than any buffer holds.
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    Ok(Some(s))
}

fn send(mut s: &UnixStream, op: u8, data: &[u8]) -> Result<()> {
    let mut head = [op, 0, 0, 0, 0];
    head[1..].copy_from_slice(&(data.len() as u32).to_le_bytes());
    s.write_all(&head)?;
    Ok(s.write_all(data)?)
}

fn ask(mut s: &UnixStream, op: u8, data: &Value) -> Result<Value> {
    send(s, op, data.to_string().as_bytes())?;
    let mut n = [0; 4];
    s.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n) as usize;
    if n > 1 << 16 {
        bail!("the app's answer makes no sense");
    }
    let mut text = vec![0; n];
    s.read_exact(&mut text)?;
    let v: Value = serde_json::from_slice(&text)?;
    match v["error"].as_str() {
        Some(e) => Err(anyhow!("{e}")),
        None => Ok(v),
    }
}

/// None where there is no app to play through.
pub fn sink() -> Option<Sink> {
    let v = ask(&connect().ok()??, b'C', &json!({})).ok()?;
    Some(Sink {
        name: v["name"].as_str().unwrap_or_default().to_string(),
        channels: v["channels"].as_u64().unwrap_or(2) as u32,
        codecs: v["codecs"].as_array()?.iter().filter_map(|c| c.as_str().map(str::to_string)).collect(),
    })
}

pub struct Link {
    socket: UnixStream,
    channels: usize,
    rate: u32,
    layout: Layout,
    pub samples: Samples,
    /// Android has a way past its mixer for this. Whether it could use that it doesn't say, but for a bitstream.
    pub direct: bool,
    /// The device's name.
    pub name: String,
    buf: Vec<u8>,
}

impl Link {
    /// `exact`: to the HDMI device, past the mixer if it can be. None where there is no app to play through, or when
    /// not `exact` and it would only be stereo, which needs no app.
    pub fn open(fmt: &PcmFormat, exact: bool, buffer_ms: u32) -> Result<Option<Link>> {
        let layouts = match fmt.spdif {
            // The channels of a bitstream are only how it is carried.
            Some(_) => {
                let to = if fmt.channels == 2 { &[0, 1][..] } else { &SEVEN_ONE };
                vec![Layout { mask: to.iter().map(|&c| bit(c)).sum(), route: Route::Places((0..to.len()).map(Some).collect()) }]
            }
            None => layouts(fmt.channels as usize, &fmt.chmap),
        };
        let Some(socket) = connect()? else { return Ok(None) };
        let v = ask(&socket, b'O', &json!({
            "rate": fmt.rate, "bits": fmt.bits, "bitstream": fmt.spdif, "exact": exact, "buffer": buffer_ms,
            "layouts": layouts.iter().map(|l| l.mask).collect::<Vec<_>>(),
        }))?;
        let layout = v["layout"].as_u64().and_then(|i| layouts.get(i as usize)).context("the app's answer makes no sense")?.clone();
        if !exact && layout.mask.count_ones() < 3 {
            return Ok(None);
        }
        let samples = match v["samples"].as_str() {
            Some("s16") => Samples::S16,
            Some("s24") => Samples::S24,
            Some("s32") => Samples::S32,
            Some("float") => Samples::Float,
            _ => bail!("the app's answer makes no sense"),
        };
        Ok(Some(Link {
            socket,
            channels: fmt.channels as usize,
            rate: fmt.rate,
            layout,
            samples,
            direct: v["direct"] == true,
            name: v["name"].as_str().unwrap_or_default().to_string(),
            buf: Vec::new(),
        }))
    }

    /// Channels at the device, and whether others were folded into them.
    pub fn plays(&self) -> (u32, bool) {
        (self.layout.mask.count_ones(), matches!(self.layout.route, Route::Mix(_)))
    }

    /// How many frames are still to be heard.
    fn told(&self) -> Result<i64> {
        let mut b = [0; 12];
        (&self.socket).read_exact(&mut b).context("the app doesn't answer")?;
        match i32::from_le_bytes(b[..4].try_into().unwrap()) {
            0.. => Ok(i64::from_le_bytes(b[4..].try_into().unwrap())),
            -6 => bail!("the audio device is gone"),
            e => bail!("Android's audio error {e}"),
        }
    }

    fn tell(&self, op: u8, data: &[u8]) -> Result<i64> {
        send(&self.socket, op, data)?;
        self.told()
    }

    pub fn write(&mut self, samples: &[i32]) -> Result<()> {
        let mut buf = std::mem::take(&mut self.buf);
        pack(&mut buf, samples, self.channels, &self.layout.route, self.samples);
        let frame = self.samples.bytes() * self.layout.mask.count_ones() as usize;
        let done = buf.chunks((1 << 16) / frame * frame).try_for_each(|b| self.tell(b'W', b).map(|_| ()));
        self.buf = buf;
        done
    }

    pub fn delay_secs(&self) -> f64 {
        self.tell(b'Q', &[]).map_or(0.0, |n| n.max(0) as f64 / self.rate as f64)
    }

    pub fn pause(&mut self, on: bool) {
        let _ = self.tell(b'P', &[on as u8]);
    }

    pub fn flush(&mut self) {
        let _ = self.tell(b'F', &[]);
    }

    /// Returns when all has been heard.
    pub fn drain(&mut self) {
        let _ = self.tell(b'D', &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEREO: u32 = 0xc;
    const M51: u32 = 0xfc;
    const M71: u32 = 0x18fc;

    fn masks(chmap: &[i32]) -> Vec<u32> {
        layouts(chmap.len(), chmap).iter().map(|l| l.mask).collect()
    }

    #[test]
    fn usual_layouts() {
        assert_eq!(masks(&[2]), [4, STEREO]);
        assert_eq!(masks(&[0, 1]), [STEREO]);
        assert_eq!(masks(&[0, 1, 2, 3, 4, 5]), [M51, M71, STEREO]);
        // 5.1 with its surrounds at the sides is first called what Android calls it.
        assert_eq!(masks(&[0, 1, 2, 3, 9, 10]), [M51, 0x183c, M71, STEREO]);
        assert_eq!(masks(&[0, 1, 2, 3, 4, 5, 9, 10]), [M71, M51, STEREO]);
        // Quadraphonic, and three channels: as they are, else with silence.
        assert_eq!(masks(&[0, 1, 4, 5]), [0xcc, M51, M71, STEREO]);
        assert_eq!(masks(&[0, 1, 2]), [0x1c, M51, M71, STEREO]);
        // Atmos: Android's own masks for 5.1.2, 7.1.2 and 7.1.4 come first.
        assert_eq!(masks(&[0, 1, 2, 3, 9, 10, 12, 14])[0], 3145980);
        assert_eq!(masks(&[0, 1, 2, 3, 4, 5, 9, 10, 12, 14])[0], 3152124);
        assert_eq!(masks(&[0, 1, 2, 3, 4, 5, 9, 10, 12, 14, 15, 17]), [743676, M71, M51, STEREO]);
        // No names.
        assert_eq!(masks(&[-1; 6]), [M51, M71, STEREO]);
    }

    /// Every layout puts every channel somewhere, and in a place of its name.
    #[test]
    fn nothing_is_lost() {
        for chmap in [&[0, 1, 2, 3, 9, 10][..], &[2, 0, 1, 9, 10, 3], &[0, 1, 2, 3, 4, 5, 9, 10], &[0, 1, 8], &[0, 1, 2, 3, 9, 10, 12, 14]] {
            for l in layouts(chmap.len(), chmap) {
                match &l.route {
                    Route::Places(p) => {
                        assert_eq!(p.len(), l.mask.count_ones() as usize);
                        for i in 0..chmap.len() {
                            assert_eq!(p.iter().filter(|c| **c == Some(i)).count(), 1, "{chmap:?} {l:?}");
                        }
                        // Front left is the first of any.
                        assert_eq!(chmap[p[0].unwrap()], 0);
                    }
                    Route::Mix(m) => assert!(m.len() == l.mask.count_ones() as usize && m.iter().all(|r| r.len() == chmap.len())),
                }
            }
        }
    }

    #[test]
    fn samples_as_the_device_takes_them() {
        let pack = |s: &[i32], n, route: Route, to| {
            let mut b = vec![9];
            super::pack(&mut b, s, n, &route, to);
            b
        };
        let s = [0x1234_5600, -0x1234_5600];
        let swap = Route::Places(vec![Some(1), None, Some(0)]);
        assert_eq!(pack(&s, 2, swap.clone(), Samples::S24), [0x00, 0xaa, 0xcb, 0xed, 0, 0, 0, 0x56, 0x34, 0x12][1..]);
        assert_eq!(pack(&s, 2, swap, Samples::S16), [0xcb, 0xed, 0, 0, 0x34, 0x12]);
        // Floats hold 24 bits whole.
        for v in [i32::MAX, i32::MIN, 0x7fff_ff00, 0x100, -0x100] {
            let b = pack(&[v], 1, Route::Places(vec![Some(0)]), Samples::Float);
            let f = f32::from_le_bytes(b.try_into().unwrap());
            assert!((-1.0..1.0).contains(&f));
            assert_eq!((f * 8388608.0) as i32, v >> 8);
        }
        assert_eq!(pack(&[1000 << 16, 3000 << 16], 2, Route::Mix(vec![vec![0.5, 0.5]]), Samples::S16), 2000i16.to_le_bytes());
    }

    /// A pretend app: what is asked of it, and that its answers are followed.
    #[test]
    fn speaks_with_the_app() {
        use std::os::linux::net::SocketAddrExt;
        let name = format!("barfoo-test-{}", std::process::id());
        let at = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind_addr(&at).unwrap();
        let app = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..3 {
                let (mut s, _) = listener.accept().unwrap();
                let mut head = [0; 5];
                while s.read_exact(&mut head).is_ok() {
                    let mut data = vec![0; u32::from_le_bytes(head[1..].try_into().unwrap()) as usize];
                    s.read_exact(&mut data).unwrap();
                    let json = |mut s: &UnixStream, t: &str| {
                        s.write_all(&(t.len() as u32).to_le_bytes()).unwrap();
                        s.write_all(t.as_bytes()).unwrap();
                    };
                    match head[0] {
                        b'C' => json(&s, r#"{"name":"Amp","channels":8,"codecs":["truehd"]}"#),
                        b'O' => {
                            let v: Value = serde_json::from_slice(&data).unwrap();
                            // Takes 5.1 only, and no 96 kHz.
                            match v["layouts"].as_array().unwrap().iter().position(|m| m == M51) {
                                Some(i) if v["rate"] != 96000 => json(&s, &json!({"layout": i, "samples": "s24", "direct": true, "name": "Amp"}).to_string()),
                                _ => json(&s, r#"{"error":"no such rate"}"#),
                            }
                        }
                        op => {
                            seen.push((op, data));
                            s.write_all(&0i32.to_le_bytes()).unwrap();
                            s.write_all(&4800i64.to_le_bytes()).unwrap();
                        }
                    }
                }
            }
            seen
        });
        // No other test looks at this.
        std::env::set_var("BARFOO_SINK", &name);
        let fmt = |rate| PcmFormat { rate, channels: 4, bits: 24, chmap: vec![0, 1, 9, 10], spdif: None };
        assert_eq!(sink().unwrap().codecs, ["truehd"]);
        assert_eq!(Link::open(&fmt(96000), true, 500).err().unwrap().to_string(), "no such rate");
        let mut l = Link::open(&fmt(48000), true, 500).unwrap().unwrap();
        std::env::remove_var("BARFOO_SINK");
        assert_eq!((l.plays(), l.direct, l.samples, &l.name[..]), ((6, false), true, Samples::S24, "Amp"));
        l.write(&[256, 512, 768, 1024]).unwrap();
        l.pause(true);
        assert_eq!(l.delay_secs(), 0.1);
        drop(l);
        let seen = app.join().unwrap();
        assert_eq!(seen[0], (b'W', vec![1, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 4, 0, 0]));
        assert_eq!(seen[1..], [(b'P', vec![1]), (b'Q', vec![])]);
    }
}
