//! Dolby Atmos in TrueHD, made into sound for the speakers there are, or for headphones. `mlp`
//! decodes the objects and reads where they are; here they are placed.
//!
//! How Dolby's own renderer does it isn't published in full, so this one doesn't give the same
//! samples. It goes by what is: the metadata's meaning in ETSI TS 103 420, and the panner in ITU-R
//! BS.2127-1. Not used, as their meaning isn't given: the levels some streams have for smaller sets
//! of speakers, how large a screen is, and how near an object is to be on headphones.

mod ears;
mod pan;
#[cfg(test)]
mod tests;

use crate::mlp::oamd::{Metadata, Object, Update};
use crate::mlp::MAX_UNIT;
use ears::Ears;
use pan::Panner;
use std::collections::VecDeque;
use std::f32::consts::FRAC_1_SQRT_2;

/// The most speakers in a layout, those that headphones stand for included.
const SPEAKERS: usize = 16;
type Gains = [f32; SPEAKERS];

/// While an object moves, its gains are worked out anew after so many samples. No change is quicker.
const STEP: usize = 32;
const COUNT: [f32; STEP] = {
    let (mut count, mut i) = ([0.0; STEP], 0);
    while i < STEP {
        count[i] = (i + 1) as f32;
        i += 1;
    }
    count
};

/// What Atmos can be rendered for, as the settings have it, with what the window shows.
pub const LAYOUTS: [(&str, &str); 8] = [
    ("headphones", "Headphones"),
    ("2.0", "Stereo"),
    ("5.1", "5.1"),
    ("7.1", "7.1"),
    ("5.1.2", "5.1.2 (two height speakers)"),
    ("5.1.4", "5.1.4 (four height speakers)"),
    ("7.1.2", "7.1.2 (two height speakers)"),
    ("7.1.4", "7.1.4 (four height speakers)"),
];

/// A speaker: its FFmpeg channel id, and where it stands in the room (see `Object::place`).
type Speaker = (i32, [f32; 3]);

const LFE: i32 = 3;
const FRONT: [Speaker; 4] = [(0, [-1.0, 1.0, 0.0]), (1, [1.0, 1.0, 0.0]), (2, [0.0, 1.0, 0.0]), (LFE, [0.0; 3])];
const BACK: [Speaker; 2] = [(4, [-1.0, -1.0, 0.0]), (5, [1.0, -1.0, 0.0])];
const SIDE: [Speaker; 2] = [(9, [-1.0, 0.0, 0.0]), (10, [1.0, 0.0, 0.0])];
const TOP: [Speaker; 2] = [(12, [-1.0, 0.0, 1.0]), (14, [1.0, 0.0, 1.0])];
const TOPS: [Speaker; 4] = [(12, [-1.0, 1.0, 1.0]), (14, [1.0, 1.0, 1.0]), (15, [-1.0, -1.0, 1.0]), (17, [1.0, -1.0, 1.0])];
/// Only for headphones; the numbers mean nothing. In front of the sides, and above them.
const MORE: [Speaker; 4] = [(-1, [-1.0, 0.5, 0.0]), (-1, [1.0, 0.5, 0.0]), (-1, [-1.0, 0.0, 1.0]), (-1, [1.0, 0.0, 1.0])];

/// The directions of the speakers that headphones stand for: to the right and up, in degrees.
const DIRECTIONS: [Option<[f64; 2]>; SPEAKERS] = [
    Some([-30.0, 0.0]),
    Some([30.0, 0.0]),
    Some([0.0, 0.0]),
    None,
    Some([-140.0, 0.0]),
    Some([140.0, 0.0]),
    Some([-95.0, 0.0]),
    Some([95.0, 0.0]),
    Some([-40.0, 45.0]),
    Some([40.0, 45.0]),
    Some([-140.0, 45.0]),
    Some([140.0, 45.0]),
    Some([-60.0, 0.0]),
    Some([60.0, 0.0]),
    Some([-90.0, 50.0]),
    Some([90.0, 50.0]),
];

/// Where the channels of a bed belong, by `oamd`'s numbers.
const BED: [[f32; 3]; crate::mlp::oamd::SPEAKERS] = [
    [-1.0, 1.0, 0.0],
    [1.0, 1.0, 0.0],
    [0.0, 1.0, 0.0],
    [0.0; 3],
    [-1.0, 0.0, 0.0],
    [1.0, 0.0, 0.0],
    [-1.0, -1.0, 0.0],
    [1.0, -1.0, 0.0],
    [-1.0, 1.0, 1.0],
    [1.0, 1.0, 1.0],
    [-1.0, 0.0, 1.0],
    [1.0, 0.0, 1.0],
    [-1.0, -1.0, 1.0],
    [1.0, -1.0, 1.0],
    [-1.0, 0.5, 0.0],
    [1.0, 0.5, 0.0],
    [0.0; 3],
];

/// The place in a bed of an FFmpeg channel, for a stretch of a stream without objects.
fn label(id: i32) -> u8 {
    match id {
        0..=3 => id as u8,
        4 | 5 => id as u8 + 2,
        9 | 10 => id as u8 - 5,
        12 => 8,
        14 => 9,
        // In the middle or anywhere else: in front.
        _ => 2,
    }
}

fn layout(name: &str) -> Option<Vec<Speaker>> {
    Some(match name {
        "2.0" => FRONT[..2].to_vec(),
        "5.1" => [&FRONT[..], &BACK].concat(),
        "7.1" => [&FRONT[..], &BACK, &SIDE].concat(),
        "5.1.2" => [&FRONT[..], &BACK, &TOP].concat(),
        "5.1.4" => [&FRONT[..], &BACK, &TOPS].concat(),
        "7.1.2" => [&FRONT[..], &BACK, &SIDE, &TOP].concat(),
        "7.1.4" => [&FRONT[..], &BACK, &SIDE, &TOPS].concat(),
        "headphones" => [&FRONT[..], &BACK, &SIDE, &TOPS, &MORE].concat(),
        _ => return None,
    })
}

/// Whether a setting names one of the layouts.
pub fn known(name: &str) -> bool {
    LAYOUTS.iter().any(|l| l.0 == name)
}

/// One of the stream's channels.
#[derive(Clone)]
struct Sound {
    /// The speaker of the bed it belongs to; none for an object.
    bed: Option<u8>,
    from: Object,
    to: Object,
    /// When it left `from`, and how long it takes to `to`.
    start: u64,
    ramp: usize,
    /// It goes over from one set of gains to another without passing the places between.
    fade: Option<[Gains; 2]>,
    gains: Gains,
    moving: bool,
}

pub struct Renderer {
    speakers: Vec<Speaker>,
    lfe: Option<usize>,
    /// There are speakers above; there is but one pair of surrounds; there is none.
    above: bool,
    paired: bool,
    flat: bool,
    ears: Option<Ears>,
    /// For each kind of forbidden zone, made when it is first needed.
    panners: [Option<Panner>; 14],
    sounds: Vec<Sound>,
    bed: Vec<u8>,
    /// Metadata has come since the start or the last seek.
    known: bool,
    warp: bool,
    /// Samples rendered.
    now: u64,
    /// What is still to come, by the sample it begins at.
    updates: VecDeque<(u64, Update)>,
    buses: Box<[[f32; MAX_UNIT]; SPEAKERS]>,
}

impl Renderer {
    /// None when there is no such layout.
    pub fn new(name: &str, rate: u32) -> Option<Self> {
        let speakers = layout(name)?;
        let has = |id| speakers.iter().any(|s| s.0 == id);
        Some(Renderer {
            lfe: speakers.iter().position(|s| s.0 == LFE),
            above: has(12),
            paired: has(4) && !has(9),
            flat: !has(4),
            ears: (name == "headphones").then(|| Ears::new(rate, &DIRECTIONS)),
            panners: Default::default(),
            sounds: vec![],
            bed: vec![],
            known: false,
            warp: false,
            now: 0,
            updates: VecDeque::new(),
            buses: Box::new([[0.0; MAX_UNIT]; SPEAKERS]),
            speakers,
        })
    }

    /// The FFmpeg ids of the channels it gives.
    pub fn chmap(&self) -> Vec<i32> {
        let count = if self.ears.is_some() { 2 } else { self.speakers.len() };
        self.speakers[..count].iter().map(|s| s.0).collect()
    }

    /// Forget all, for another place in the stream.
    pub fn reset(&mut self) {
        self.sounds.clear();
        self.updates.clear();
        self.known = false;
        if let Some(e) = &mut self.ears {
            e.reset();
        }
    }

    /// So many samples are missing.
    pub fn pass(&mut self, samples: usize) {
        self.now += samples as u64;
    }

    /// Render an access unit of `unit` samples, 24 bits each, a column for each channel, and add its
    /// first `count` to `out`: interleaved, left-justified and at a quarter of the level, as together the
    /// objects can go beyond full scale. `bed` has a bit for each speaker whose channel comes first; the
    /// metadata may say otherwise.
    pub fn render(&mut self, samples: &[[i32; MAX_UNIT]], bed: u32, metadata: &[Metadata], unit: usize, count: usize, out: &mut Vec<i32>) {
        if self.sounds.len() != samples.len() || (!self.known && bed != self.bed.iter().fold(0, |b, s| b | 1 << s)) {
            self.settle((0..BED.len() as u8).filter(|s| bed >> s & 1 != 0).collect(), samples.len());
        }
        for m in metadata {
            if m.updates.is_empty() {
                continue;
            }
            if m.bed != self.bed {
                self.settle(m.bed.clone(), samples.len());
            }
            self.warp = m.warp;
            for u in &m.updates {
                let at = self.now + u.at as u64;
                // What was to come later is out of date.
                self.updates.retain(|(t, _)| *t < at);
                // Before the first is known, all is silent: rather have it early.
                self.updates.push_back((if self.known { at } else { self.now }, u.clone()));
                self.known = true;
            }
        }
        self.buses.iter_mut().for_each(|b| b[..unit].fill(0.0));
        let mut sounds = std::mem::take(&mut self.sounds);
        let mut plain = [0.0; MAX_UNIT];
        for (n, (sound, samples)) in sounds.iter_mut().zip(samples).enumerate() {
            self.sound(n, sound, &samples[..unit], &mut plain);
        }
        self.sounds = sounds;
        self.now += unit as u64;
        while self.updates.front().is_some_and(|(at, _)| *at < self.now) {
            self.updates.pop_front();
        }
        if let Some(ears) = &mut self.ears {
            ears.listen(&mut self.buses, unit);
        }
        let channels = if self.ears.is_some() { 2 } else { self.speakers.len() };
        let start = out.len();
        out.resize(start + count * channels, 0);
        let mut whole = [0; MAX_UNIT];
        for (c, bus) in self.buses[..channels].iter().enumerate() {
            for (to, v) in whole[..count].iter_mut().zip(bus) {
                *to = quarter_level(*v);
            }
            for (row, v) in out[start..].chunks_exact_mut(channels).zip(&whole[..count]) {
                row[c] = *v;
            }
        }
    }

    /// Render interleaved, left-justified samples of ordinary channels, which `out` has from `start` on.
    pub fn channels(&mut self, chmap: &[i32], out: &mut Vec<i32>, start: usize) {
        let plain = out.split_off(start);
        let labels: Vec<u8> = chmap.iter().map(|id| label(*id)).collect();
        if self.known || self.bed != labels {
            self.updates.clear();
            self.settle(labels, chmap.len());
            self.known = false;
        }
        let mut columns = vec![[0; MAX_UNIT]; chmap.len()];
        for rows in plain.chunks(MAX_UNIT * chmap.len()) {
            for (i, row) in rows.chunks_exact(chmap.len()).enumerate() {
                columns.iter_mut().zip(row).for_each(|(c, v)| c[i] = v >> 8);
            }
            let unit = rows.len() / chmap.len();
            let bed = self.bed.iter().fold(0, |b, s| b | 1 << s);
            self.render(&columns, bed, &[], unit, unit, out);
        }
    }

    /// So many channels, of which the first belong to the speakers of `bed`.
    fn settle(&mut self, bed: Vec<u8>, channels: usize) {
        self.sounds.clear();
        for n in 0..channels {
            let label = bed.get(n).copied();
            // Objects are silent until it is known where they are.
            let state = Object { gain: if label.is_some() { 1.0 } else { 0.0 }, ..Default::default() };
            let mut sound = Sound { bed: label, from: state, to: state, start: 0, ramp: 0, fade: None, gains: [0.0; SPEAKERS], moving: false };
            sound.gains = self.gains(&sound, &state);
            self.sounds.push(sound);
        }
        self.bed = bed;
    }

    /// Add one channel's samples to the speakers.
    fn sound(&mut self, n: usize, sound: &mut Sound, samples: &[i32], plain: &mut [f32; MAX_UNIT]) {
        // A silent one needs no gains on its way, only those at the end.
        let mut all = 0;
        for (p, v) in plain.iter_mut().zip(samples) {
            *p = *v as f32;
            all |= v;
        }
        let silent = all == 0;
        let samples = &plain[..samples.len()];
        let mut at = 0;
        let mut next = 0;
        while at < samples.len() {
            let time = self.now + at as u64;
            while let Some((_, u)) = self.updates.get(next).filter(|(t, _)| *t <= time) {
                next += 1;
                if let Some(to) = u.objects.get(n).copied() {
                    let ramp = u.ramp;
                    self.go(sound, to, ramp, time);
                }
            }
            let mut end = samples.len();
            if let Some((t, _)) = self.updates.get(next) {
                end = end.min((*t - self.now) as usize);
            }
            if !sound.moving {
                if !silent {
                    for (bus, gain) in self.buses.iter_mut().zip(&sound.gains).filter(|(_, g)| **g != 0.0) {
                        bus[at..end].iter_mut().zip(&samples[at..end]).for_each(|(b, v)| *b += *v * gain);
                    }
                }
                at = end;
                continue;
            }
            let last = sound.start + sound.ramp as u64;
            end = end.min(if silent { end } else { at + STEP }).min(at + (last - time) as usize);
            let part = (time + (end - at) as u64 - sound.start) as f32 / sound.ramp as f32;
            let to = match &sound.fade {
                Some([a, b]) => std::array::from_fn(|i| a[i] + (b[i] - a[i]) * part),
                None => self.gains(sound, &between(&sound.from, &sound.to, part)),
            };
            if !silent {
                let step = 1.0 / (end - at) as f32;
                for ((bus, a), b) in self.buses.iter_mut().zip(&sound.gains).zip(&to).filter(|((_, a), b)| **a != 0.0 || **b != 0.0) {
                    let by = (b - a) * step;
                    for ((o, v), i) in bus[at..end].iter_mut().zip(&samples[at..end]).zip(&COUNT) {
                        *o += v * (a + by * i);
                    }
                }
            }
            sound.gains = to;
            at = end;
            if part >= 1.0 {
                (sound.moving, sound.from, sound.fade) = (false, sound.to, None);
            }
        }
    }

    /// Send a sound on its way to a new state.
    fn go(&mut self, sound: &mut Sound, to: Object, ramp: usize, time: u64) {
        let mut from = match sound.moving {
            true => between(&sound.from, &sound.to, (time - sound.start) as f32 / sound.ramp as f32),
            false => sound.to,
        };
        let mut to = to;
        // What can't be heard needn't move.
        if to.gain == 0.0 {
            to = Object { gain: 0.0, ..from };
        } else if from.gain == 0.0 {
            from = Object { gain: 0.0, ..to };
        }
        if to == from && !sound.moving {
            sound.to = to;
            return;
        }
        let same = (from.snap, from.zones, from.above, from.outside) == (to.snap, to.zones, to.above, to.outside);
        sound.fade = (sound.bed.is_none() && (to.snap || !same)).then(|| [sound.gains, self.gains(sound, &to)]);
        (sound.from, sound.to, sound.start, sound.ramp, sound.moving) = (from, to, time, ramp.max(STEP), true);
    }

    /// How much of a sound goes to each speaker.
    fn gains(&mut self, sound: &Sound, o: &Object) -> Gains {
        if o.gain == 0.0 {
            return [0.0; SPEAKERS];
        }
        let mut place = o.place;
        let gains = match sound.bed.map(usize::from) {
            Some(3 | 16) => {
                let mut gains = [0.0; SPEAKERS];
                if let Some(n) = self.lfe {
                    gains[n] = o.gain;
                }
                return gains;
            }
            Some(label) => {
                place = BED[label];
                if self.paired && (4..6).contains(&label) {
                    place[1] = -1.0;
                }
                self.panner(0, true).point(place)
            }
            None => {
                if o.outside {
                    let far = place.iter().fold(0.0, |m: f32, v| m.max(v.abs()));
                    if far > 0.0 {
                        place = place.map(|v| v / far);
                    }
                }
                if self.warp && self.paired {
                    place[1] = (2.0 * place[1] - 1.0).max(-1.0);
                }
                // Nothing stands below the listener.
                place[2] = place[2].max(0.0);
                let panner = self.panner(o.zones, o.above);
                let pan = |x: f32| {
                    let at = [x.clamp(-1.0, 1.0), place[1], place[2]];
                    if o.snap {
                        panner.nearest(at)
                    } else if o.size == [0.0; 3] {
                        panner.point(at)
                    } else {
                        panner.extended(at, o.size)
                    }
                };
                if o.divergence > 0.0 {
                    let [a, b, c] = [pan(place[0]), pan(place[0] - 1.0), pan(place[0] + 1.0)];
                    let (middle, side) = ((1.0 - o.divergence) / (1.0 + o.divergence), o.divergence / (1.0 + o.divergence));
                    std::array::from_fn(|i| (middle * a[i] * a[i] + side * (b[i] * b[i] + c[i] * c[i])).sqrt())
                } else {
                    pan(place[0])
                }
            }
        };
        // What comes from elsewhere than the speakers there are is taken down, as usual in a downmix.
        let less = |part: f32| 1.0 - (1.0 - FRAC_1_SQRT_2) * part.clamp(0.0, 1.0);
        let mut level = o.gain;
        if self.flat {
            level *= less(1.0 - place[1]);
        }
        if !self.above {
            level *= less(place[2]);
        }
        gains.map(|g| g * level)
    }

    /// The panner for the speakers outside the forbidden zone.
    fn panner(&mut self, zones: u8, above: bool) -> &Panner {
        let zones = zones as usize % 7;
        let speakers = &self.speakers;
        self.panners[2 * zones + above as usize].get_or_insert_with(|| {
            let all = || speakers.iter().map(|s| s.1).enumerate().filter(|(n, _)| speakers[*n].0 != LFE);
            let allowed: Vec<_> = all().filter(|(_, p)| !forbidden(zones, above, *p)).collect();
            Panner::new(&if allowed.is_empty() { all().collect() } else { allowed })
        })
    }
}

/// Whether an object with this restriction may not be heard from a speaker at `p`.
fn forbidden(zones: usize, above: bool, [x, y, z]: [f32; 3]) -> bool {
    !above && z > 0.4995
        || match zones {
            // Not from the back; not from the sides; only from the middle and the back; only from the
            // screen; only from around.
            1 => y < -0.419,
            2 => x.abs() > 0.758 && y > -0.419 && y < 0.839,
            3 => x.abs() > 0.161 && y > 0.5 || x.abs() > 0.516 && y > -0.707 && y < 0.5,
            4 => y < 0.839,
            5 => y > 0.5,
            _ => false,
        }
}

/// A sample as `Renderer::render` gives it. What is cut off is far below the last bit that is kept.
#[inline(always)]
fn quarter_level(v: f32) -> i32 {
    // The greatest number below the limit.
    const MOST: f32 = 2_147_483_520.0;
    let v = v * 64.0;
    let v = if v > -MOST { v } else { -MOST };
    let v = if v < MOST { v } else { MOST };
    // SAFETY: it is within the limits, and a NaN has become one of them.
    unsafe { v.to_int_unchecked() }
}

/// The state a part of the way from one to another.
fn between(a: &Object, b: &Object, part: f32) -> Object {
    if part >= 1.0 {
        return *b;
    }
    let mix = |a: f32, b: f32| a + (b - a) * part;
    let three = |a: [f32; 3], b: [f32; 3]| [mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2])];
    Object {
        gain: mix(a.gain, b.gain),
        place: three(a.place, b.place),
        size: three(a.size, b.size),
        divergence: mix(a.divergence, b.divergence),
        ..*b
    }
}

/// Brings what `Renderer::render` gives back to its level, and turns it down for a moment where it
/// goes beyond full scale. What doesn't isn't touched.
#[derive(Default)]
pub struct Limiter {
    /// The last samples, which can't be given out before it is known what follows them.
    held: Vec<i32>,
    /// Where they begin, in seconds.
    at: f64,
    gain: f32,
    /// Kept for its memory.
    gains: Vec<f32>,
}

impl Limiter {
    /// How long before a peak it begins, and how fast it lets go after it.
    const AHEAD: f32 = 0.004;
    const RELEASE: f32 = 0.12;

    pub fn reset(&mut self) {
        self.held.clear();
    }

    /// Take `data`, which begins at `at`, and leave what can be given out. When it is the `last`, that is
    /// all of it. Returns where it begins.
    pub fn run(&mut self, data: &mut Vec<i32>, at: f64, channels: usize, rate: u32, last: bool) -> f64 {
        const FULL: f32 = (1u32 << 29) as f32;
        let ahead = (rate as f32 * Self::AHEAD) as usize;
        let start = if self.held.is_empty() {
            self.gain = 1.0;
            at
        } else {
            self.held.append(data);
            std::mem::swap(&mut self.held, data);
            self.at
        };
        let frames = data.len() / channels;
        let keep = if last { 0 } else { ahead.min(frames) };
        let out = frames - keep;
        let whole = |row: &mut [i32]| row.iter_mut().for_each(|v| *v = ((*v + 32) >> 6).min((1 << 23) - 1) << 8);
        let gains = &mut self.gains;
        gains.clear();
        // As a rule nothing is too loud.
        if self.gain >= 1.0 && data.iter().fold(0, |all, v| all | (v ^ v >> 31)) < 1 << 29 {
            whole(&mut data[..out * channels]);
        } else {
            gains.extend(data.chunks_exact(channels).map(|row| {
                let peak = row.iter().fold(0, |m, v| m.max(v.unsigned_abs()));
                // A hair below, for the rounding.
                if peak < 1 << 29 { 1.0 } else { FULL * 0.999_999 / peak as f32 }
            }));
            // Down in a straight line to each peak.
            let slope = 1.0 / ahead.max(1) as f32;
            for i in (1..frames).rev() {
                gains[i - 1] = gains[i - 1].min(gains[i] + slope);
            }
        }
        let release = 1.0 / (rate as f32 * Self::RELEASE);
        for (row, wanted) in data.chunks_exact_mut(channels).zip(&*gains).take(out) {
            self.gain = wanted.min(self.gain + release);
            if self.gain >= 1.0 {
                self.gain = 1.0;
                whole(row);
            } else {
                row.iter_mut().for_each(|v| *v = ((*v as f32 * self.gain / 64.0).round() as i32).clamp(-1 << 23, (1 << 23) - 1) << 8);
            }
        }
        self.held.extend_from_slice(&data[out * channels..]);
        data.truncate(out * channels);
        self.at = start + out as f64 / rate.max(1) as f64;
        start
    }
}
