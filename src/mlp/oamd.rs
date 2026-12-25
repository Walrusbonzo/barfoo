// Ported from the Rust crate oamd 0.1.3 (https://github.com/truehdd/oamd): its reading of object
// audio metadata. Changed for barfoo: only what the renderer uses is kept.
//
// Copyright 2025-2026 Rainbaby
//
// Licensed under the Apache License, Version 2.0: see COPYING.truehd at the root of this
// repository for the full text.

//! Object audio metadata: which of the channels of Dolby Atmos belong to speakers, and where the
//! others, the objects, are in the room, how loud and how large, from when on. The format is
//! described in ETSI TS 103 420.

use super::objects::variable;
use super::Bits;

/// The speakers a bed's channels can belong to, in the order they come in: L R C LFE Ls Rs Lb Rb,
/// front, side and back pair above, wide pair, second LFE.
pub const SPEAKERS: usize = 17;

/// The speakers of a bed given by ten bits, a pair or one for each.
pub fn standard_bed(bits: u32) -> u32 {
    const MASKS: [u32; 10] = [0x3, 0x4, 0x8, 0x30, 0xc0, 0x300, 0xc00, 0x3000, 0xc000, 0x1_0000];
    MASKS.iter().enumerate().filter(|(i, _)| bits >> i & 1 != 0).fold(0, |all, (_, m)| all | m)
}

/// How an object is to be heard.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Object {
    /// A factor, 0 for silence.
    pub gain: f32,
    /// From left to right, from back to front and from the floor to the ceiling, each from -1 to 1.
    /// The listener's ears are at the origin, and the ordinary speakers at the height 0.
    pub place: [f32; 3],
    /// Width, depth and height, 1 for all of the room.
    pub size: [f32; 3],
    /// Which speakers are to stay silent: 0 for none.
    pub zones: u8,
    /// The speakers above may be used.
    pub above: bool,
    /// Only the nearest speaker is to be used.
    pub snap: bool,
    /// How much of it goes to its left and right instead, up to 1.
    pub divergence: f32,
    /// Outside the room, in the direction of `place`.
    pub outside: bool,
}

impl Default for Object {
    fn default() -> Self {
        Object { gain: 0.0, place: [0.0; 3], size: [0.0; 3], zones: 0, above: true, snap: false, divergence: 0.0, outside: false }
    }
}

/// New values for all objects, which are to be reached `ramp` samples after sample `at`.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub at: usize,
    pub ramp: usize,
    pub objects: Vec<Object>,
}

/// A payload of metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata {
    /// The speakers of the channels that come before the objects, numbered as in `SPEAKERS`.
    pub bed: Vec<u8>,
    /// Where there is but one pair of surround speakers, what is at the listener's sides belongs there.
    pub warp: bool,
    pub updates: Vec<Update>,
}

/// An object as it is stored, before the extended metadata adds to it.
#[derive(Clone, Copy)]
struct Stored {
    active: bool,
    /// In decibels, -128 for silence.
    gain: i32,
    /// From 0 to 1 each, from left to right and from front to back; the height from -1 to 1.
    place: [f32; 3],
    distant: bool,
    zones: u8,
    above: bool,
    size: [f32; 3],
    snap: bool,
    divergence: f32,
    /// What more exact metadata adds to `place`.
    more: [f32; 3],
}

const SILENT: i32 = -128;
const RESET: Stored = Stored {
    active: false,
    gain: SILENT,
    place: [0.5, 0.5, 0.0],
    distant: false,
    zones: 0,
    above: true,
    size: [0.0; 3],
    snap: false,
    divergence: 0.0,
    more: [0.0; 3],
};

/// A count of `n` bits, which goes on in `m` more when all of them are set.
fn count(bits: &mut Bits, n: u32, m: u32) -> usize {
    let v = bits.get(n);
    (v + if v == (1 << n) - 1 { bits.get(m) } else { 0 }) as usize
}

/// Read a payload that counts its samples from `at` on. None if it is damaged or of an unknown kind.
pub fn read(payload: &[u8], at: usize) -> Option<Metadata> {
    let bits = &mut Bits::new(payload);
    if bits.get(2) != 0 {
        // Only version 0 is described.
        return None;
    }
    let objects = count(bits, 5, 7) + 1;
    let mut metadata = Metadata::default();
    // Channels that aren't objects of their own: the bed's, and sound fields.
    let mut fixed = 0;
    if bits.flag() {
        if bits.flag() {
            metadata.bed.push(3);
            fixed = 1;
        }
    } else {
        let content = bits.get(4);
        if content & 1 != 0 {
            bits.skip(1);
            let beds = if bits.flag() { bits.get(3) + 2 } else { 1 };
            for _ in 0..beds {
                let mask = if bits.flag() {
                    1 << 3
                } else if bits.flag() {
                    standard_bed(bits.get(10))
                } else {
                    bits.get(17)
                };
                metadata.bed.extend((0..SPEAKERS as u8).filter(|s| mask >> s & 1 != 0));
            }
            fixed = metadata.bed.len();
        }
        if content & 2 != 0 {
            // Sound fields: nothing is known of how to play them.
            bits.skip(3);
            return None;
        }
        if content & 4 != 0 {
            count(bits, 5, 7);
        }
        if content & 8 != 0 {
            let more = bits.get(4) as usize + 1;
            bits.skip(8 * more);
        }
    }
    let alternate = bits.flag();
    let elements = count(bits, 4, 5);
    let mut updates: Vec<(usize, usize)> = Vec::new();
    // For each object its states, one for each of the updates.
    let mut stored: Vec<Stored> = Vec::new();
    for _ in 0..elements {
        let id = bits.get(4);
        let size = 8 * (variable(bits, 4, 4) as usize + 1);
        let end = bits.at() + size;
        bits.skip(if alternate { 5 } else { 1 });
        match id {
            1 => (updates, stored) = positions(bits, objects, fixed, at)?,
            2 => {
                // Of the levels for smaller sets of speakers that follow, it isn't known which is for
                // which set.
                metadata.warp = bits.get(2) == 1;
            }
            5 => {
                let before = stored.clone();
                extend(bits, &mut stored, fixed, updates.len());
                if bits.at() > end {
                    stored = before;
                }
            }
            _ => {}
        }
        if bits.overran() {
            return None;
        }
        // An object element may be longer than it says.
        if id != 1 || bits.at() < end {
            bits.go_to(end);
        }
    }
    let count = updates.len();
    for (n, (at, ramp)) in updates.into_iter().enumerate() {
        let mut objects = Vec::with_capacity(stored.len() / count);
        objects.extend(stored.chunks_exact(count).map(|states| states[n].object()));
        metadata.updates.push(Update { at, ramp, objects });
    }
    Some(metadata)
}

/// When the updates begin and how long they take, and each object's state at each.
type Positions = (Vec<(usize, usize)>, Vec<Stored>);

/// Read the object element.
fn positions(bits: &mut Bits, objects: usize, fixed: usize, at: usize) -> Option<Positions> {
    const RAMPS: [u32; 16] = [32, 64, 128, 256, 320, 480, 1000, 1001, 1024, 1600, 1601, 1602, 1920, 2000, 2002, 2048];
    let offset = match bits.get(2) {
        0 => 0,
        1 => [8, 16, 18, 24][bits.get(2) as usize],
        2 => bits.get(5) as usize,
        _ => return None,
    };
    let count = bits.get(3) as usize + 1;
    let updates = (0..count)
        .map(|_| {
            let begin = at + offset + 32 * bits.get(6) as usize;
            let ramp = match bits.get(2) {
                0 => 0,
                1 => 512,
                2 => 1536,
                _ if bits.flag() => RAMPS[bits.get(4) as usize],
                _ => bits.get(11),
            };
            (begin, ramp as usize)
        })
        .collect();
    if !bits.flag() {
        bits.skip(5);
    }
    // The gains of the object before.
    let mut gains = [0; 8];
    let mut all: Vec<Stored> = Vec::with_capacity(objects.min(super::ROW) * count);
    for n in 0..objects {
        let mut before = RESET;
        for (update, gain) in gains.iter_mut().enumerate().take(count) {
            let mut o = Stored { active: !bits.flag(), ..before };
            // 0 for what is usual, 1 for everything anew, 2 for all as before, 3 for some of it.
            let kind = if !o.active { 0 } else if update == 0 { 1 } else { bits.get(2) };
            if kind == 0 {
                o.gain = SILENT;
            } else if kind & 1 != 0 {
                let which = if kind == 1 { 3 } else { bits.get(2) };
                if which & 1 != 0 {
                    o.gain = match bits.get(2) {
                        0 => 0,
                        1 => SILENT,
                        2 => match bits.get(6) as i32 {
                            v @ 0..=14 => 15 - v,
                            v => 14 - v,
                        },
                        _ => if n == 0 { 0 } else { *gain },
                    };
                }
                if which & 2 != 0 && !bits.flag() {
                    // How important it is.
                    bits.skip(5);
                }
            }
            *gain = o.gain;
            let kind = if !o.active || n < fixed { 0 } else if update == 0 { 1 } else { bits.get(2) };
            if kind == 0 {
                o = Stored { active: o.active, gain: o.gain, ..RESET };
            } else if kind & 1 != 0 {
                let which = if kind == 1 { 15 } else { bits.get(4) };
                o.render(bits, which, update == 0);
            }
            if bits.flag() {
                let more = bits.get(4) as usize + 1;
                bits.skip(8 * more);
            }
            all.push(o);
            before = o;
        }
        if bits.overran() {
            return None;
        }
    }
    Some((updates, all))
}

impl Stored {
    /// Read `which` parts of where and how an object is heard.
    fn render(&mut self, bits: &mut Bits, which: u32, first: bool) {
        if which & 1 != 0 {
            let place = if !first && bits.flag() {
                let [x, y, z] = self.place;
                [x + bits.signed(3) as f32 / 62.0, y + bits.signed(3) as f32 / 62.0, z + bits.signed(3) as f32 / 15.0]
            } else {
                let (x, y) = (bits.get(6) as f32 / 62.0, bits.get(6) as f32 / 62.0);
                let sign = if bits.flag() { 1.0 } else { -1.0 };
                [x, y, sign * bits.get(4) as f32 / 15.0]
            };
            self.place = [place[0].clamp(0.0, 1.0), place[1].clamp(0.0, 1.0), place[2].clamp(-1.0, 1.0)];
            self.distant = bits.flag();
            if self.distant && !bits.flag() {
                // How far: all are at the wall or beyond it.
                bits.skip(4);
            }
        }
        if which & 2 != 0 {
            // 7 stands for none.
            self.zones = bits.get(3) as u8 % 7;
            self.above = bits.flag();
        }
        if which & 4 != 0 {
            let part = |v: u32| v as f32 / 31.0;
            self.size = match bits.get(2) {
                1 => [part(bits.get(5)); 3],
                2 => [part(bits.get(5)), part(bits.get(5)), part(bits.get(5))],
                _ => [0.0; 3],
            };
        }
        if which & 8 != 0 && bits.flag() {
            // Its place is meant relative to a screen, which is taken to be as wide as the room.
            bits.skip(5);
        }
        self.snap = bits.flag();
    }

    fn object(&self) -> Object {
        let place = |i: usize| self.place[i] + self.more[i];
        Object {
            gain: factor(self.gain),
            place: [place(0).clamp(0.0, 1.0) * 2.0 - 1.0, 1.0 - place(1).clamp(0.0, 1.0) * 2.0, place(2).clamp(-1.0, 1.0)],
            size: self.size,
            zones: self.zones,
            above: self.above,
            snap: self.snap,
            divergence: self.divergence,
            outside: self.distant,
        }
    }
}

/// The factor for a gain in decibels, which are from -49 to 15 or `SILENT`.
fn factor(gain: i32) -> f32 {
    static FACTORS: std::sync::OnceLock<[f32; 65]> = std::sync::OnceLock::new();
    let factors = FACTORS.get_or_init(|| std::array::from_fn(|i| 10f32.powf((i as i32 - 49) as f32 / 20.0)));
    factors.get((gain + 49) as usize).copied().unwrap_or(0.0)
}

/// Read the extended object element: divergence, and places more exactly. There are `count` states of
/// each object.
fn extend(bits: &mut Bits, stored: &mut [Stored], fixed: usize, count: usize) {
    let Some(stored) = stored.get_mut(fixed * count..) else { return };
    const TABLE: [f32; 4] = [0.500755, 0.608529, 0.704833, 1.0];
    const STEPS: [f32; 4] = [1.0, 2.0, -1.0, -2.0];
    if bits.flag() {
        for states in stored.chunks_exact_mut(count.max(1)) {
            let mut before = 0.0;
            for o in states {
                o.divergence = if !o.active || !bits.flag() {
                    0.0
                } else {
                    match bits.get(2) {
                        0 => TABLE[bits.get(2) as usize],
                        1 => before,
                        2 => DIVERGENCE[bits.get(6) as usize],
                        _ => {
                            bits.skip(6);
                            0.0
                        }
                    }
                };
                before = o.divergence;
            }
        }
    }
    if bits.flag() {
        for o in stored.iter_mut().filter(|o| o.active) {
            if bits.flag() {
                let which = bits.get(3);
                for (i, part) in [310.0, 310.0, 75.0].into_iter().enumerate() {
                    if which >> i & 1 != 0 {
                        o.more[i] = STEPS[bits.get(2) as usize] / part;
                    }
                }
            }
        }
    }
}

/// The divergence for each of its codes.
const DIVERGENCE: [f32; 64] = [
    0.0, 0.0, 0.004026, 0.00716, 0.012731, 0.020173, 0.028485, 0.04021,
    0.050582, 0.063601, 0.079914, 0.100299, 0.125666, 0.140532, 0.157027, 0.175282,
    0.195417, 0.217536, 0.241718, 0.268002, 0.296377, 0.326766, 0.359017, 0.392895,
    0.428081, 0.464184, 0.500755, 0.537316, 0.573389, 0.608529, 0.642346, 0.674524,
    0.704833, 0.733123, 0.75932, 0.783416, 0.805451, 0.825506, 0.843686, 0.860112,
    0.874914, 0.888222, 0.900168, 0.910875, 0.920461, 0.929035, 0.936698, 0.943544,
    0.949656, 0.955112, 0.95998, 0.964322, 0.968195, 0.974729, 0.979923, 0.98405,
    0.98733, 0.989935, 0.992874, 0.994955, 0.996817, 0.99821, 0.998993, 1.0,
];
