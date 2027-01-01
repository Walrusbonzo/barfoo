//! macOS output through Core Audio, with the same interface as the ALSA output (output.rs).
//!
//! A named device (or "default") is taken over ("hog mode") and set to the music's own rate, in the smallest
//! whole-number format that holds every bit: nothing mixes, resamples or turns the sound down. The samples pass
//! Core Audio as 32-bit floats, which hold 24 bits exactly. The System output (`config::PIPEWIRE_DEVICE`) is
//! shared with other programs: macOS mixes it and resamples as needed.
//!
//! Bitstreams aren't sent: compressed formats are decoded.

use crate::decode::PcmFormat;
use anyhow::{anyhow, bail, Result};
use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

type Id = u32;
type Status = i32;
type Unit = *mut c_void;

const fn code(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

const GLOBAL: u32 = code(b"glob");
const OUTPUT: u32 = code(b"outp");
const SYSTEM: Id = 1;

/// AudioStreamBasicDescription.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Described {
    rate: f64,
    format: u32,
    flags: u32,
    packet_bytes: u32,
    packet_frames: u32,
    frame_bytes: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

/// AudioStreamRangedDescription.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Ranged {
    format: Described,
    lowest: f64,
    highest: f64,
}

const PCM: u32 = code(b"lpcm");
const FLOAT: u32 = 1;
const SIGNED: u32 = 1 << 2;
const PACKED: u32 = 1 << 3;
const NON_MIXABLE: u32 = 1 << 6;

#[repr(C)]
struct ComponentDescription {
    kind: u32,
    sub_kind: u32,
    maker: u32,
    flags: u32,
    mask: u32,
}

#[repr(C)]
struct Buffer {
    channels: u32,
    bytes: u32,
    data: *mut c_void,
}

#[repr(C)]
struct Buffers {
    number: u32,
    first: [Buffer; 1],
}

type Render = extern "C" fn(*mut c_void, *mut u32, *const c_void, u32, u32, *mut Buffers) -> Status;

#[repr(C)]
struct Callback {
    render: Render,
    with: *mut c_void,
}

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyDataSize(id: Id, what: *const Address, n: u32, q: *const c_void, size: *mut u32) -> Status;
    fn AudioObjectGetPropertyData(id: Id, what: *const Address, n: u32, q: *const c_void, size: *mut u32, to: *mut c_void) -> Status;
    fn AudioObjectSetPropertyData(id: Id, what: *const Address, n: u32, q: *const c_void, size: u32, from: *const c_void) -> Status;
}

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioComponentFindNext(after: *mut c_void, what: *const ComponentDescription) -> *mut c_void;
    fn AudioComponentInstanceNew(component: *mut c_void, unit: *mut Unit) -> Status;
    fn AudioComponentInstanceDispose(unit: Unit) -> Status;
    fn AudioUnitSetProperty(unit: Unit, what: u32, scope: u32, element: u32, from: *const c_void, size: u32) -> Status;
    fn AudioUnitInitialize(unit: Unit) -> Status;
    fn AudioUnitUninitialize(unit: Unit) -> Status;
    fn AudioOutputUnitStart(unit: Unit) -> Status;
    fn AudioOutputUnitStop(unit: Unit) -> Status;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringGetCString(s: *const c_void, to: *mut u8, size: isize, encoding: u32) -> u8;
    fn CFRelease(what: *const c_void);
}

fn ok(s: Status, what: &str) -> Result<()> {
    if s == 0 {
        return Ok(());
    }
    // Most are four letters.
    let letters = s.to_be_bytes();
    if letters.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        bail!("{what}: Core Audio error '{}'", String::from_utf8_lossy(&letters));
    }
    bail!("{what}: Core Audio error {s}")
}

fn address(selector: &[u8; 4], scope: u32) -> Address {
    Address { selector: code(selector), scope, element: 0 }
}

/// What a property holds: as many `T` as there are. `T` must be plain numbers.
fn list<T: Copy + Default>(id: Id, selector: &[u8; 4], scope: u32) -> Vec<T> {
    let (what, mut size) = (address(selector, scope), 0);
    // SAFETY: the memory is as large as `size` says, and any bytes are valid numbers.
    unsafe {
        if AudioObjectGetPropertyDataSize(id, &what, 0, std::ptr::null(), &mut size) != 0 {
            return Vec::new();
        }
        let mut all = vec![T::default(); size as usize / size_of::<T>()];
        size = (all.len() * size_of::<T>()) as u32;
        if all.is_empty() || AudioObjectGetPropertyData(id, &what, 0, std::ptr::null(), &mut size, all.as_mut_ptr().cast()) != 0 {
            return Vec::new();
        }
        all.truncate(size as usize / size_of::<T>());
        all
    }
}

fn one<T: Copy + Default>(id: Id, selector: &[u8; 4], scope: u32) -> Option<T> {
    list(id, selector, scope).first().copied()
}

fn set<T>(id: Id, selector: &[u8; 4], scope: u32, value: &T) -> Status {
    // SAFETY: `value` is as large as said.
    unsafe { AudioObjectSetPropertyData(id, &address(selector, scope), 0, std::ptr::null(), size_of::<T>() as u32, (value as *const T).cast()) }
}

/// The name macOS shows for a device.
fn name(dev: Id) -> Option<String> {
    let s = one::<usize>(dev, b"lnam", GLOBAL).filter(|s| *s != 0)? as *const c_void;
    let mut text = [0u8; 512];
    const UTF8: u32 = 0x0800_0100;
    // SAFETY: the string is ours to release, and the text ends with a zero within its size.
    let done = unsafe {
        let done = CFStringGetCString(s, text.as_mut_ptr(), text.len() as isize, UTF8);
        CFRelease(s);
        done
    };
    let end = text.iter().position(|b| *b == 0)?;
    (done != 0 && end > 0).then(|| String::from_utf8_lossy(&text[..end]).into_owned())
}

/// The channels of each of a device's streams.
fn widths(dev: Id) -> Vec<usize> {
    // An AudioBufferList, as 32-bit words: the number of buffers, a gap, then four words for each, its channels first.
    let words: Vec<u32> = list(dev, b"slay", OUTPUT);
    let n = words.first().map_or(0, |n| *n as usize);
    (0..n).filter_map(|i| words.get(2 + i * 4)).map(|n| *n as usize).collect()
}

/// The channels a device plays, in all its streams.
fn channels_of(dev: Id) -> usize {
    widths(dev).iter().sum()
}

fn outputs() -> Vec<Id> {
    list::<Id>(SYSTEM, b"dev#", GLOBAL).into_iter().filter(|d| channels_of(*d) > 0).collect()
}

fn default_output() -> Option<Id> {
    one::<Id>(SYSTEM, b"dOut", GLOBAL).filter(|d| *d != 0)
}

/// A device by the name macOS shows for it; "default" and the System output are the one macOS plays through.
fn find(device: &str) -> Result<Id> {
    if device == "default" || device == crate::config::PIPEWIRE_DEVICE {
        return default_output().ok_or_else(|| anyhow!("no audio output device"));
    }
    outputs()
        .into_iter()
        .find(|d| name(*d).is_some_and(|n| n.eq_ignore_ascii_case(device)))
        .ok_or_else(|| anyhow!("no audio device named {device} (see barfoo devices)"))
}

/// Core Audio's name for a speaker as barfoo numbers them (WAV's order); -1 where it is another one.
fn speaker(label: u32, rear: bool) -> i32 {
    match label {
        1..=4 => label as i32 - 1,
        // The surrounds are those at the sides where there are others behind them.
        5 | 6 if rear => label as i32 + 4,
        5 | 6 => label as i32 - 1,
        7..=9 => label as i32 - 1,
        10 | 11 => label as i32 - 1,
        12..=18 => label as i32 - 1,
        33 | 34 => label as i32 - 29,
        _ => -1,
    }
}

/// The two channels that stereo is to come from, as chosen in Audio MIDI Setup, counted from 1.
fn pair_of(dev: Id) -> Vec<u32> {
    list(dev, b"dch2", OUTPUT)
}

/// The speakers of so many channels when only `pair` is in use. Where that names none of them: the usual ones.
fn stereo(pair: &[u32], channels: usize) -> Vec<i32> {
    match *pair {
        [l, r] if l != r && [l, r].iter().all(|c| (1..=channels).contains(&(*c as usize))) => {
            (1..=channels as u32).map(|c| if c == l { 0 } else if c == r { 1 } else { -1 }).collect()
        }
        _ => usual(channels),
    }
}

/// The speaker at each of a device's channels, for a source of `source` channels.
fn speakers_of(dev: Id, channels: usize, source: usize) -> Vec<i32> {
    // An AudioChannelLayout: a tag, a mask, a number, and five words for each channel, its label first.
    let words: Vec<u32> = list(dev, b"srnd", OUTPUT);
    let ids: Vec<i32> = match words[..] {
        [0, _, n, ref rest @ ..] => {
            let labels: Vec<u32> = rest.chunks_exact(5).take(n as usize).map(|c| c[0]).collect();
            let rear = labels.contains(&33);
            labels.iter().map(|l| speaker(*l, rear)).collect()
        }
        [0x10000, mask, ..] => (0..18).filter(|b| mask >> b & 1 == 1).collect(),
        _ => Vec::new(),
    };
    if ids.len() == channels && ids.contains(&0) && ids.contains(&1) {
        return ids;
    }
    if source <= 2 { stereo(&pair_of(dev), channels) } else { usual(channels) }
}

/// The usual speakers of so many channels, where a device doesn't name its own.
fn usual(channels: usize) -> Vec<i32> {
    let known: &[i32] = match channels {
        1 => &[2],
        4 => &[0, 1, 4, 5],
        6 => &[0, 1, 2, 3, 4, 5],
        8 => &[0, 1, 2, 3, 4, 5, 9, 10],
        _ => &[0, 1],
    };
    (0..channels).map(|i| known.get(i).copied().unwrap_or(-1)).collect()
}

/// For each of the device's channels the source channel that it plays (None: silence), or None where a channel of the
/// source would have no place.
fn place(chmap: &[i32], channels: usize, device: &[i32]) -> Option<Vec<Option<usize>>> {
    if channels == 1 {
        // From both front speakers, or the only one.
        let fronts = device.contains(&0) && device.contains(&1);
        return Some(device.iter().enumerate().map(|(i, d)| (if fronts { matches!(d, 0 | 1) } else { i == 0 }).then_some(0)).collect());
    }
    if chmap.len() != channels || chmap.iter().any(|c| *c < 0) {
        // Channels that name no speaker go out in the order they have.
        return (device.len() >= channels).then(|| (0..device.len()).map(|i| (i < channels).then_some(i)).collect());
    }
    let find = |c: i32| chmap.iter().position(|s| *s == c);
    let map: Vec<Option<usize>> = device
        .iter()
        .map(|d| {
            let twin = match d {
                4 | 5 => d + 5,
                9 | 10 => d - 5,
                -1 => return None,
                _ => return find(*d),
            };
            // Side and back surrounds stand in for each other, where the other has no place of its own.
            find(*d).or_else(|| if device.contains(&twin) { None } else { find(twin) })
        })
        .collect();
    (0..channels).all(|s| map.contains(&Some(s))).then_some(map)
}

/// How the source's channels become the device's.
enum Way {
    Placed(Vec<Option<usize>>),
    /// Weights, `[device channel][source channel]`.
    Folded(Vec<Vec<f64>>),
}

/// Fewer speakers than the source has: folded down with the converter's matrix.
fn folded(chmap: &[i32], device: &[i32]) -> Way {
    let to: Vec<i32> = match device {
        [_] => vec![2],
        d if d.len() >= 6 && !d.contains(&-1) => d.to_vec(),
        _ => vec![0, 1],
    };
    let rows = crate::convert::matrix(chmap, &to);
    let silent = vec![0.0; chmap.len()];
    Way::Folded(
        device
            .iter()
            .enumerate()
            .map(|(i, d)| to.iter().position(|t| t == d).or((device.len() == 1 && i == 0).then_some(0)).map_or_else(|| silent.clone(), |r| rows[r].clone()))
            .collect(),
    )
}

/// Samples on their way to the device. One thread writes, Core Audio's reads.
struct Ring {
    samples: Box<[AtomicI32]>,
    /// Samples written and read since the beginning.
    written: AtomicUsize,
    read: AtomicUsize,
}

impl Ring {
    fn new(samples: usize) -> Self {
        Ring { samples: (0..samples).map(|_| AtomicI32::new(0)).collect(), written: AtomicUsize::new(0), read: AtomicUsize::new(0) }
    }

    fn held(&self) -> usize {
        // (What is read never passes what is written, so this order can't go below 0.)
        let read = self.read.load(Ordering::Acquire);
        self.written.load(Ordering::Acquire) - read
    }

    /// As many as there is room for; how many that was.
    fn put(&self, from: &[i32]) -> usize {
        let n = from.len().min(self.samples.len() - self.held());
        let at = self.written.load(Ordering::Relaxed);
        for (i, v) in from[..n].iter().enumerate() {
            self.samples[(at + i) % self.samples.len()].store(*v, Ordering::Relaxed);
        }
        self.written.store(at + n, Ordering::Release);
        n
    }

    /// Fills `to`, with silence where there is nothing more.
    fn take(&self, to: &mut [i32]) {
        let n = to.len().min(self.held());
        let at = self.read.load(Ordering::Relaxed);
        for (i, v) in to[..n].iter_mut().enumerate() {
            *v = self.samples[(at + i) % self.samples.len()].load(Ordering::Relaxed);
        }
        to[n..].fill(0);
        self.read.store(at + n, Ordering::Release);
    }

    /// Only while nothing reads.
    fn clear(&self) {
        self.read.store(self.written.load(Ordering::Acquire), Ordering::Release);
    }
}

extern "C" fn render(with: *mut c_void, _: *mut u32, _: *const c_void, _: u32, _: u32, to: *mut Buffers) -> Status {
    // SAFETY: `with` is the ring of a DeviceOut, which disposes of the unit before the ring. The samples are interleaved
    // 32-bit ones, as the unit was told, so there is one buffer.
    unsafe {
        let b = &(*to).first[0];
        if !b.data.is_null() {
            (*with.cast::<Ring>()).take(std::slice::from_raw_parts_mut(b.data.cast(), b.bytes as usize / 4));
        }
    }
    0
}

/// How the device plays the samples.
pub struct SampleFormat {
    /// The bits of the device's format; None: shared.
    bits: Option<u32>,
    float: bool,
    folded: Option<usize>,
}

impl std::fmt::Debug for SampleFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.bits {
            Some(bits) => write!(f, "{bits}-bit{} (exclusive)", if self.float { " float" } else { "" })?,
            None => f.write_str("shared: mixed by macOS")?,
        }
        match self.folded {
            Some(n) => write!(f, ", downmixed from {n} ch"),
            None => Ok(()),
        }
    }
}

/// The device taken over last, and the formats that its streams had before.
static BEFORE: Mutex<Option<(Id, Vec<(Id, Described)>)>> = Mutex::new(None);

fn format_of(stream: Id) -> Option<Described> {
    one(stream, b"pft ", GLOBAL)
}

/// Notes the formats of a device that is being taken over, unless that was done for the track before.
fn remember(dev: Id) {
    if BEFORE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|b| b.0 == dev) {
        return;
    }
    give_back();
    let formats = list::<Id>(dev, b"stm#", OUTPUT).into_iter().filter_map(|s| Some((s, format_of(s)?))).collect();
    *BEFORE.lock().unwrap_or_else(|e| e.into_inner()) = Some((dev, formats));
}

/// Sets the device taken over last to what it was before, for the other programs.
fn give_back() {
    let Some((_, formats)) = BEFORE.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    let set: Vec<_> = formats.into_iter().filter(|(s, f)| format_of(*s) != Some(*f) && set(*s, b"pft ", GLOBAL, f) == 0).collect();
    // Waited for: a track started meanwhile would take the format on its way out for its own.
    let begun = Instant::now();
    while set.iter().any(|(s, f)| format_of(*s) != Some(*f)) && begun.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A device that is only barfoo's until this is dropped.
struct Hog {
    dev: Id,
    /// The next track opens it again at once: its format stays until then.
    followed: bool,
}

impl Hog {
    fn take(dev: Id, device: &str) -> Result<Self> {
        let own = std::process::id() as i32;
        let hog = match one::<i32>(dev, b"oink", GLOBAL) {
            Some(p) if p == own => Hog { dev, followed: false },
            Some(p) if p != -1 => bail!("{device} is in use by another program"),
            _ => {
                ok(set(dev, b"oink", GLOBAL, &own), &format!("take over {device}"))?;
                // Setting it gives an answer, too: whose it is now.
                if one::<i32>(dev, b"oink", GLOBAL).is_some_and(|p| p != own) {
                    bail!("macOS doesn't let barfoo take exclusive control of {device}");
                }
                Hog { dev, followed: false }
            }
        };
        remember(dev);
        Ok(hog)
    }
}

impl Drop for Hog {
    fn drop(&mut self) {
        if !self.followed {
            give_back();
        }
        set(self.dev, b"oink", GLOBAL, &-1i32);
    }
}

/// How many bits of a sample a device format keeps.
fn kept(f: &Described) -> u32 {
    if f.flags & FLOAT != 0 { f.bits.min(24) } else { f.bits }
}

/// The best of a stream's formats for the source: the one that holds every bit (or, failing that, 24 and more of 32) in the
/// fewest, with as few channels as possible, but `channels` at least.
fn choose(all: &[Ranged], fmt: &PcmFormat, channels: u32) -> Option<Described> {
    fitting(all, fmt)
        .filter(|f| f.channels >= channels)
        .min_by_key(|f| (f.channels, (f.bits as i32 - fmt.bits.max(16) as i32).unsigned_abs(), f.flags & FLOAT))
}

/// A stream's formats that have the source's rate and keep its bits.
fn fitting<'a>(all: &'a [Ranged], fmt: &PcmFormat) -> impl Iterator<Item = Described> + 'a {
    let (least, rate) = (fmt.bits.min(24) as u32, fmt.rate as f64);
    all.iter()
        .filter(move |r| {
            let f = &r.format;
            let fits = (r.lowest..=r.highest).contains(&rate) || f.rate == rate;
            f.format == PCM && fits && f.flags & NON_MIXABLE == 0 && f.flags & (FLOAT | SIGNED) != 0 && kept(f) >= least
        })
        .map(move |r| Described { rate, ..r.format })
}

/// A format for each stream, given what each can do and how many channels it has now, so that the first ones have `channels`
/// together. Those after them may have none that fits.
fn plan(streams: &[(Vec<Ranged>, u32)], fmt: &PcmFormat, channels: u32) -> Option<Vec<Option<Described>>> {
    let (mut left, mut formats) = (channels, Vec::new());
    for (all, now) in streams {
        if left == 0 {
            formats.push(choose(all, fmt, *now));
            continue;
        }
        let f = choose(all, fmt, left).or_else(|| choose(all, fmt, fitting(all, fmt).map(|f| f.channels).max()?))?;
        left = left.saturating_sub(f.channels);
        formats.push(Some(f));
    }
    (left == 0).then_some(formats)
}

fn refused(device: &str, fmt: &PcmFormat) -> anyhow::Error {
    anyhow!("{device} does not accept {} Hz, {} bit, {} channels", fmt.rate, fmt.bits, fmt.channels)
}

/// Sets a device to the source's own rate, in formats that keep its bits. Returns each stream's; None: one that can't do that.
fn set_up(dev: Id, device: &str, fmt: &PcmFormat) -> Result<Vec<Option<Described>>> {
    let streams: Vec<Id> = list(dev, b"stm#", OUTPUT);
    let can: Vec<_> = streams.iter().map(|s| (list(*s, b"pfta", GLOBAL), format_of(*s).map_or(0, |f| f.channels))).collect();
    // Mono goes to two speakers.
    let least = (fmt.channels as u32).max(2);
    // Those chosen for stereo may not be the first two.
    let reach = if fmt.channels <= 2 { pair_of(dev).into_iter().max().unwrap_or(0).max(least) } else { least };
    let mut want = plan(&can, fmt, reach).or_else(|| plan(&can, fmt, least)).ok_or_else(|| refused(device, fmt))?;
    let there = |want: &[Option<Described>]| {
        streams.iter().zip(want).all(|(s, f)| f.is_none() || format_of(*s) == *f) && one::<f64>(dev, b"nsrt", GLOBAL) == Some(fmt.rate as f64)
    };
    if there(&want) {
        return Ok(want);
    }
    for (i, s) in streams.iter().enumerate() {
        let Some(f) = want[i] else { continue };
        let done = ok(set(*s, b"pft ", GLOBAL, &f), &format!("set {device} to {} Hz", fmt.rate));
        if i == 0 {
            done?;
        } else if done.is_err() {
            want[i] = None;
        }
    }
    // It takes its time, and a receiver has to follow.
    let begun = Instant::now();
    while !there(&want) {
        if begun.elapsed() > Duration::from_secs(3) {
            return Err(refused(device, fmt));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(want)
}

/// The format with the fewest bits among those of the streams that are played to. None where one of them has none that fits.
fn narrowest(map: &[Option<usize>], widths: &[usize], formats: &[Option<Described>]) -> Option<Described> {
    let of = widths.iter().enumerate().flat_map(|(i, n)| std::iter::repeat_n(i, *n));
    let used: Option<Vec<Described>> = map.iter().zip(of).filter(|(src, _)| src.is_some()).map(|(_, i)| formats.get(i).copied().flatten()).collect();
    used?.into_iter().min_by_key(kept)
}

/// An output unit of Core Audio's.
struct Output(Unit);

impl Output {
    fn new(dev: Id, rate: u32, channels: usize, ring: *const Ring) -> Result<Self> {
        let what = ComponentDescription { kind: code(b"auou"), sub_kind: code(b"ahal"), maker: code(b"appl"), flags: 0, mask: 0 };
        let mut unit = std::ptr::null_mut();
        // SAFETY: the component is the system's own; the values are as large as said.
        unsafe {
            let component = AudioComponentFindNext(std::ptr::null_mut(), &what);
            if component.is_null() {
                bail!("macOS has no audio output unit");
            }
            ok(AudioComponentInstanceNew(component, &mut unit), "open the audio output")?;
            let out = Output(unit);
            let frame = channels as u32 * 4;
            let format = Described {
                rate: rate as f64, format: PCM, flags: SIGNED | PACKED, packet_bytes: frame, packet_frames: 1, frame_bytes: frame,
                channels: channels as u32, bits: 32, reserved: 0,
            };
            const CURRENT_DEVICE: u32 = 2000;
            const STREAM_FORMAT: u32 = 8;
            const SET_RENDER_CALLBACK: u32 = 23;
            const IN_ALL: u32 = 0;
            const IN_INPUT: u32 = 1;
            ok(AudioUnitSetProperty(unit, CURRENT_DEVICE, IN_ALL, 0, (&raw const dev).cast(), 4), "choose the device")?;
            ok(
                AudioUnitSetProperty(unit, STREAM_FORMAT, IN_INPUT, 0, (&raw const format).cast(), size_of::<Described>() as u32),
                &format!("macOS does not accept {rate} Hz, {channels} channels"),
            )?;
            let from = Callback { render, with: ring as *mut c_void };
            ok(AudioUnitSetProperty(unit, SET_RENDER_CALLBACK, IN_INPUT, 0, (&raw const from).cast(), size_of::<Callback>() as u32), "feed the device")?;
            ok(AudioUnitInitialize(unit), "start the audio output")?;
            Ok(out)
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: the unit is ours, and nothing uses it after this.
        unsafe {
            AudioOutputUnitStop(self.0);
            AudioUnitUninitialize(self.0);
            AudioComponentInstanceDispose(self.0);
        }
    }
}

/// How long the device may take nothing before it counts as stuck.
const STALLED: Duration = Duration::from_secs(3);

pub struct DeviceOut {
    // In this order they are dropped: the unit reads the ring, and holds the device.
    unit: Output,
    ring: Box<Ring>,
    hog: Option<Hog>,
    pub fmt: PcmFormat,
    pub sample_format: SampleFormat,
    way: Way,
    /// Channels of the device.
    channels: usize,
    running: bool,
    /// How long the device itself goes on after it took the last samples.
    behind: Duration,
    /// In shared mode: the device macOS played through as this was opened, and when that was last asked.
    chosen: Option<(Id, Instant)>,
    buf: Vec<i32>,
}

impl DeviceOut {
    pub fn open(device: &str, fmt: &PcmFormat, buffer_ms: u32) -> Result<Self> {
        let out = Self::open_it(device, fmt, buffer_ms);
        if out.is_err() {
            // The track before may have left its format for this one.
            give_back();
        }
        out
    }

    fn open_it(device: &str, fmt: &PcmFormat, buffer_ms: u32) -> Result<Self> {
        if let Some(codec) = fmt.spdif {
            bail!("barfoo can't send a {codec} bitstream on macOS");
        }
        let dev = find(device)?;
        let shared = device == crate::config::PIPEWIRE_DEVICE;
        let (hog, formats) = if shared {
            (None, Vec::new())
        } else {
            let hog = Hog::take(dev, device)?;
            (Some(hog), set_up(dev, device, fmt)?)
        };
        let channels = channels_of(dev);
        if channels == 0 {
            bail!("{device} has no output channels");
        }
        let speakers = speakers_of(dev, channels, fmt.channels as usize);
        // Two channels that name no speaker are left and right, wherever these are.
        let chmap = if fmt.channels == 2 && fmt.chmap.iter().all(|c| *c < 0) { &[0, 1][..] } else { &fmt.chmap };
        let way = match place(chmap, fmt.channels as usize, &speakers) {
            Some(map) => Way::Placed(map),
            None if shared => {
                let ids = if fmt.chmap.len() == fmt.channels as usize { fmt.chmap.clone() } else { vec![-1; fmt.channels as usize] };
                // All of them, or the two for stereo.
                let whole = channels >= 6 && !speakers.contains(&-1);
                folded(&ids, &if whole { speakers } else { speakers_of(dev, channels, 2) })
            }
            None => bail!("{device} has no speakers for some of the {} channels (see Audio MIDI Setup)", fmt.channels),
        };
        let set = match &way {
            Way::Placed(map) if !shared => Some(narrowest(map, &widths(dev), &formats).ok_or_else(|| refused(device, fmt))?),
            _ => None,
        };
        let ring = Box::new(Ring::new((fmt.rate as usize * buffer_ms as usize / 1000).max(4096) * channels));
        let unit = Output::new(dev, fmt.rate, channels, &*ring)?;
        let frames = [b"ltnc", b"saft", b"fsiz"].into_iter().filter_map(|p| one::<u32>(dev, p, OUTPUT)).sum::<u32>();
        let behind = Duration::from_secs_f64(frames as f64 / one::<f64>(dev, b"nsrt", GLOBAL).filter(|r| *r > 0.0).unwrap_or(44_100.0)).min(Duration::from_secs(1));
        let sample_format = SampleFormat {
            bits: set.map(|s| s.bits),
            float: set.is_some_and(|s| s.flags & FLOAT != 0),
            folded: matches!(way, Way::Folded(_)).then_some(fmt.channels as usize),
        };
        Ok(DeviceOut {
            unit, ring, hog, fmt: fmt.clone(), sample_format, way, channels, running: false, behind,
            chosen: shared.then(|| (dev, Instant::now())), buf: Vec::new(),
        })
    }

    /// The next track is about to open the device again, in another format.
    #[cfg_attr(test, allow(dead_code))]
    pub fn followed(&mut self) {
        if let Some(h) = &mut self.hog {
            h.followed = true;
        }
    }

    fn set_running(&mut self, on: bool) -> Result<()> {
        if on != self.running {
            // SAFETY: the unit is open. Stopping waits for the device's thread to be done with the ring.
            ok(unsafe { if on { AudioOutputUnitStart(self.unit.0) } else { AudioOutputUnitStop(self.unit.0) } }, "the audio device")?;
            self.running = on;
        }
        Ok(())
    }

    /// Whether macOS plays through another device by now. Asked about once a second.
    fn left_behind(&mut self) -> bool {
        let Some((device, asked)) = self.chosen.as_mut().filter(|c| c.1.elapsed() > Duration::from_secs(1)) else { return false };
        *asked = Instant::now();
        default_output().is_some_and(|now| now != *device)
    }

    pub fn write(&mut self, samples: &[i32]) -> Result<()> {
        if self.left_behind() {
            // It is opened again, and then is that one.
            return Err(crate::engine::Moved.into());
        }
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        for frame in samples.chunks_exact(self.fmt.channels as usize) {
            match &self.way {
                Way::Placed(map) => buf.extend(map.iter().map(|src| src.map_or(0, |s| frame[s]))),
                // (A conversion to whole numbers ends at the largest there are.)
                Way::Folded(rows) => buf.extend(rows.iter().map(|r| r.iter().zip(frame).map(|(w, v)| w * *v as f64).sum::<f64>().round() as i32)),
            }
        }
        let done = self.feed(&buf);
        self.buf = buf;
        done
    }

    fn feed(&mut self, samples: &[i32]) -> Result<()> {
        let (mut off, mut moved) = (0, Instant::now());
        while off < samples.len() {
            let n = self.ring.put(&samples[off..]);
            if n == 0 {
                // Playback starts once the buffer is full, so it doesn't run dry at once.
                self.set_running(true)?;
                if moved.elapsed() > STALLED {
                    bail!("the audio device stopped taking samples");
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            off += n;
            moved = Instant::now();
        }
        Ok(())
    }

    /// Seconds of audio queued in the device and not yet heard.
    pub fn delay_secs(&self) -> f64 {
        (self.ring.held() / self.channels) as f64 / self.fmt.rate as f64
    }

    /// With nothing queued (after a seek) it goes on once there is something: started empty it would run dry at once.
    pub fn pause(&mut self, on: bool) {
        if on || self.delay_secs() > 0.0 {
            let _ = self.set_running(!on);
        }
    }

    /// Discard queued audio (seek, stop, manual track change).
    pub fn flush(&mut self) {
        if self.set_running(false).is_ok() {
            self.ring.clear();
        }
    }

    /// Play out queued audio (end of playlist, format change).
    pub fn drain(&mut self) {
        if self.ring.held() == 0 || self.set_running(true).is_err() {
            return;
        }
        let until = Instant::now() + Duration::from_secs_f64(self.delay_secs() + 0.5);
        while self.ring.held() > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(self.behind);
        let _ = self.set_running(false);
    }
}

/// None: compressed formats are decoded.
pub fn passthrough_codecs(_device: &str) -> Vec<String> {
    Vec::new()
}

pub struct HdmiPort {
    pub codecs: Vec<String>,
    pub device: String,
    pub monitor: String,
    pub channels: u32,
    pub connected: bool,
    hdmi: bool,
}

/// All outputs, HDMI/DisplayPort or not.
pub fn hdmi_ports() -> Vec<HdmiPort> {
    let port = |d: Id| {
        let kind = one::<u32>(d, b"tran", GLOBAL).unwrap_or(0).to_be_bytes();
        let hdmi = matches!(&kind, b"hdmi" | b"dprt");
        let monitor = match &kind {
            b"hdmi" | b"dprt" => "HDMI/DisplayPort",
            b"bltn" => "built in",
            b"usb " => "USB",
            b"blue" | b"blea" => "Bluetooth",
            b"airp" => "AirPlay",
            _ => "output",
        };
        Some(HdmiPort { codecs: Vec::new(), device: name(d)?, monitor: monitor.into(), channels: channels_of(d) as u32, connected: true, hdmi })
    };
    let mut ports: Vec<HdmiPort> = outputs().into_iter().filter_map(port).collect();
    ports.sort_by(|a, b| a.device.cmp(&b.device));
    ports
}

pub fn auto_device() -> Option<String> {
    hdmi_ports().into_iter().filter(|p| p.hdmi).max_by_key(|p| p.channels).map(|p| p.device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(rate: u32, channels: u16, bits: u16, chmap: &[i32]) -> PcmFormat {
        PcmFormat { rate, channels: channels as _, bits: bits as _, chmap: chmap.to_vec(), spdif: None }
    }

    #[test]
    fn every_channel_has_its_speaker() {
        let all = |n: usize| (0..n).map(Some).collect::<Vec<_>>();
        assert_eq!(place(&[0, 1], 2, &usual(2)), Some(all(2)));
        // Mono from both, and only from those.
        assert_eq!(place(&[2], 1, &usual(4)), Some(vec![Some(0), Some(0), None, None]));
        assert_eq!(place(&[2], 1, &usual(1)), Some(vec![Some(0)]));
        // Side surrounds from those behind, where there are only these.
        assert_eq!(place(&[0, 1, 2, 3, 9, 10], 6, &usual(6)), Some(all(6)));
        assert_eq!(place(&[0, 1, 2, 3, 9, 10], 6, &usual(8)), Some(vec![Some(0), Some(1), Some(2), Some(3), None, None, Some(4), Some(5)]));
        // A device in film order.
        assert_eq!(place(&[0, 1, 2, 3, 4, 5], 6, &[0, 2, 1, 4, 5, 3]), Some(vec![Some(0), Some(2), Some(1), Some(4), Some(5), Some(3)]));
        // No place.
        assert_eq!(place(&[0, 1, 2, 3, 4, 5], 6, &usual(2)), None);
        assert_eq!(place(&[-1; 4], 4, &usual(2)), None);
        assert_eq!(place(&[-1; 2], 2, &usual(4)), Some(vec![Some(0), Some(1), None, None]));
    }

    #[test]
    fn too_few_speakers_get_a_downmix() {
        let Way::Folded(rows) = folded(&[0, 1, 2, 3, 4, 5], &usual(4)) else { panic!() };
        assert!(rows.len() == 4 && rows[0][0] > 0.0 && rows[0][1] == 0.0 && rows[0][2] > 0.0 && rows[1][1] > 0.0);
        assert!(rows[2].iter().chain(&rows[3]).all(|w| *w == 0.0));
        let Way::Folded(rows) = folded(&[0, 1, 2, 3, 4, 5], &usual(1)) else { panic!() };
        assert!(rows.len() == 1 && rows[0][0] > 0.0 && rows[0][1] > 0.0);
    }

    #[test]
    fn formats_that_keep_every_bit() {
        let f = |rate: f64, bits, channels, flags| Ranged { format: Described { rate, format: PCM, flags, bits, channels, ..Default::default() }, lowest: rate, highest: rate };
        let all = [
            f(44_100.0, 16, 2, SIGNED), f(44_100.0, 24, 2, SIGNED), f(44_100.0, 32, 2, SIGNED), f(96_000.0, 16, 2, SIGNED),
            f(96_000.0, 24, 8, SIGNED), f(192_000.0, 24, 2, SIGNED | NON_MIXABLE), f(48_000.0, 32, 2, FLOAT),
        ];
        let got = |rate, bits, channels| choose(&all, &pcm(rate, channels, bits, &[]), (channels as u32).max(2)).map(|d| (d.bits, d.channels));
        assert_eq!(got(44_100, 16, 2), Some((16, 2)));
        assert_eq!(got(44_100, 24, 2), Some((24, 2)));
        assert_eq!(got(44_100, 32, 1), Some((32, 2)));
        // Not in 16 bits.
        assert_eq!(got(96_000, 24, 2), Some((24, 8)));
        assert_eq!(got(48_000, 24, 2), Some((32, 2)));
        assert_eq!(got(192_000, 24, 2), None);
        assert_eq!(got(88_200, 16, 2), None);
    }

    #[test]
    fn streams_together_have_the_channels() {
        let f = |rate: f64, bits, channels| Ranged { format: Described { rate, format: PCM, flags: SIGNED, bits, channels, ..Default::default() }, lowest: rate, highest: rate };
        let both = |channels| (vec![f(48_000.0, 16, channels), f(48_000.0, 24, channels)], channels);
        let got = |streams: &[(Vec<Ranged>, u32)], channels, least| {
            plan(streams, &pcm(48_000, channels, 24, &[]), least).map(|p| p.iter().map(|f| f.map(|f| (f.bits, f.channels))).collect::<Vec<_>>())
        };
        // Four streams in stereo, or one for each channel.
        assert_eq!(got(&[both(2), both(2), both(2), both(2)], 6, 6), Some(vec![Some((24, 2)); 4]));
        assert_eq!(got(&[both(1), both(1)], 2, 2), Some(vec![Some((24, 1)); 2]));
        assert_eq!(got(&[both(2), both(2)], 6, 6), None);
        // One that isn't needed may have no such format, but nothing is played to it.
        let odd = (vec![f(44_100.0, 24, 2)], 2);
        let formats = plan(&[both(2), odd], &pcm(48_000, 2, 24, &[]), 2).unwrap();
        assert!(formats[0].is_some() && formats[1].is_none());
        assert_eq!(narrowest(&[Some(0), Some(1), None, None], &[2, 2], &formats), formats[0]);
        assert_eq!(narrowest(&[None, None, Some(0), Some(1)], &[2, 2], &formats), None);
    }

    #[test]
    fn stereo_goes_where_it_is_set_to() {
        assert_eq!(stereo(&[3, 4], 8), [-1, -1, 0, 1, -1, -1, -1, -1]);
        assert_eq!(stereo(&[2, 1], 2), [1, 0]);
        // None that is there.
        for pair in [&[][..], &[3, 4], &[1, 1], &[0, 1]] {
            assert_eq!(stereo(pair, 2), usual(2));
        }
        assert_eq!(place(&[0, 1], 2, &stereo(&[3, 4], 4)), Some(vec![None, None, Some(0), Some(1)]));
        let Way::Folded(rows) = folded(&[0, 1, 2, 3, 4, 5], &stereo(&[3, 4], 4)) else { panic!() };
        assert!(rows[0].iter().all(|w| *w == 0.0) && rows[2][0] > 0.0 && rows[3][1] > 0.0);
    }

    #[test]
    fn the_ring_gives_back_what_it_got() {
        let ring = Ring::new(7);
        let (mut next, mut want) = (1, 1);
        for n in [3, 7, 1, 5, 2, 7, 7, 4] {
            let more: Vec<i32> = (next..next + n).collect();
            next += ring.put(&more) as i32;
            let mut out = vec![-1; 4];
            let held = ring.held().min(4);
            ring.take(&mut out);
            assert_eq!(out[..held], (want..want + held as i32).collect::<Vec<_>>()[..]);
            assert!(out[held..].iter().all(|v| *v == 0));
            want += held as i32;
        }
        ring.clear();
        assert_eq!(ring.held(), 0);
    }

    type Proc = extern "C" fn(Id, *const c_void, *const Buffers, *const c_void, *mut Buffers, *const c_void, *mut c_void) -> Status;

    extern "C" {
        fn AudioDeviceCreateIOProcID(dev: Id, proc: Proc, with: *mut c_void, id: *mut *mut c_void) -> Status;
        fn AudioDeviceDestroyIOProcID(dev: Id, id: *mut c_void) -> Status;
        fn AudioDeviceStart(dev: Id, id: *mut c_void) -> Status;
        fn AudioDeviceStop(dev: Id, id: *mut c_void) -> Status;
    }

    type Heard = std::sync::Mutex<Vec<f32>>;

    extern "C" fn listen(_: Id, _: *const c_void, from: *const Buffers, _: *const c_void, _: *mut Buffers, _: *const c_void, with: *mut c_void) -> Status {
        // SAFETY: `with` outlives the listening, and the device gives floats.
        unsafe {
            let b = &(*from).first[0];
            if (*from).number > 0 && !b.data.is_null() {
                (*with.cast::<Heard>()).lock().unwrap().extend_from_slice(std::slice::from_raw_parts(b.data.cast(), b.bytes as usize / 4));
            }
        }
        0
    }

    /// What a device that gives back what it plays (BlackHole, named by BARFOO_LOOPBACK) has got: every bit of 24, at the
    /// music's own rate.
    #[test]
    #[ignore = "needs a loopback device"]
    fn nothing_is_changed_on_the_way() {
        let device = std::env::var("BARFOO_LOOPBACK").unwrap();
        let dev = find(&device).unwrap();
        let formats = || list::<Id>(dev, b"stm#", OUTPUT).into_iter().map(format_of).collect::<Vec<_>>();
        let before = formats();
        // A busy machine may leave out a block: then once more. Samples that are changed never pass.
        let mut again = 6;
        let mut todo = vec![(192_000, 24), (48_000, 24), (96_000, 24), (44_100, 16)];
        while let Some((rate, bits)) = todo.pop() {
            let mut seed = 1u32;
            let sent: Vec<i32> = (0..rate as usize * 2)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    // Not the lowest value, and never 0.
                    ((seed >> (32 - bits + 1)) as i32 | 1) << (32 - bits)
                })
                .collect();
            let mut out = DeviceOut::open(&device, &pcm(rate, 2, bits as u16, &[0, 1]), 200).unwrap();
            assert_eq!(one::<f64>(dev, b"nsrt", GLOBAL), Some(rate as f64));
            let heard = Heard::new(Vec::with_capacity(rate as usize * 2 * 5));
            let mut id = std::ptr::null_mut();
            // SAFETY: `heard` stays until the listening has ended.
            unsafe {
                assert_eq!(AudioDeviceCreateIOProcID(dev, listen, (&raw const heard).cast_mut().cast(), &mut id), 0);
                assert_eq!(AudioDeviceStart(dev, id), 0);
            }
            out.write(&sent).unwrap();
            out.drain();
            std::thread::sleep(Duration::from_millis(200));
            unsafe {
                AudioDeviceStop(dev, id);
                AudioDeviceDestroyIOProcID(dev, id);
            }
            drop(out);
            assert_eq!(one::<i32>(dev, b"oink", GLOBAL), Some(-1));
            assert!(formats() == before, "the device isn't as it was");
            let heard: Vec<f32> = heard.into_inner().unwrap();
            let begin = heard.iter().position(|v| *v != 0.0).expect("nothing was heard");
            let got = &heard[begin..];
            let same = |s: &i32, g: &f32| *s as f64 / 2f64.powi(31) == *g as f64;
            let Some(wrong) = sent.iter().zip(got).position(|(s, g)| !same(s, g)).or((got.len() < sent.len()).then_some(got.len())) else {
                println!("{rate} Hz, {bits} bits: all {} samples as sent", sent.len());
                continue;
            };
            let rest = &got[wrong..];
            let silent = rest.iter().take_while(|g| **g == 0.0).count();
            // Where the music goes on after it.
            let on = &rest[silent..rest.len().min(silent + 64)];
            let at = (0..sent.len() - 64).find(|i| on.len() == 64 && sent[*i..].iter().zip(on).all(|(s, g)| same(s, g)));
            println!("{rate} Hz, {bits} bits: at sample {wrong} {silent} silent ones, then on from {at:?}");
            // Left out of the recording, or not played in time by the device, which goes on in step. Had barfoo run dry it
            // would go on from where it was.
            assert!(at.is_some_and(|at| at > wrong && (silent == 0 || at == wrong + silent)), "the samples changed, or came too late");
            again -= 1;
            assert!(again > 0, "never a whole recording");
            todo.push((rate, bits));
        }
    }

    /// Silence through a device: it takes its time, stands still when paused, and is empty when told.
    #[test]
    #[ignore = "needs a device"]
    fn a_device_plays_pauses_and_empties() {
        for device in [crate::config::PIPEWIRE_DEVICE, "default"] {
            let fmt = pcm(48_000, 2, 16, &[0, 1]);
            let mut out = DeviceOut::open(device, &fmt, 200).unwrap();
            let silence = |ms: usize| vec![0; ms * 48 * 2];
            let begun = Instant::now();
            out.write(&silence(600)).unwrap();
            let took = begun.elapsed().as_secs_f64();
            assert!(took > 0.25 && out.running && out.delay_secs() > 0.0, "{device}: {took} s");
            out.pause(true);
            let held = out.delay_secs();
            std::thread::sleep(Duration::from_millis(50));
            assert!(!out.running && out.delay_secs() == held);
            out.pause(false);
            assert!(out.running);
            out.pause(true);
            out.flush();
            out.pause(false);
            assert!(!out.running && out.delay_secs() == 0.0);
            out.write(&silence(50)).unwrap();
            assert!(!out.running);
            out.drain();
            assert!(!out.running && out.delay_secs() == 0.0);
        }
    }
}
