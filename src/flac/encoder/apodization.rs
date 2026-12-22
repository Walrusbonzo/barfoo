// Ported from libFLAC (src/libFLAC/stream_encoder.c: FLAC__stream_encoder_set_apodization;
// src/libFLAC/include/protected/stream_encoder.h: FLAC__ApodizationSpecification).
//
// Copyright (C) 2000-2009  Josh Coalson
// Copyright (C) 2011-2025  Xiph.Org Foundation
//
// Redistribution and use in source and binary forms, with or without modification, are
// permitted provided that the conditions of the Xiph.Org BSD-style licence are met: see
// COPYING.Xiph at the root of this repository for the full text and the disclaimer.

//! The apodization specification string (`tukey(0.5);partial_tukey(2)` and so on) and what it
//! parses to.

use super::super::window::{self, f64_to_i32};

/// `FLAC__MAX_APODIZATION_FUNCTIONS`
pub const MAX_APODIZATION_FUNCTIONS: usize = 32;

/// One window the encoder tries (`FLAC__ApodizationSpecification`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Apodization {
    Bartlett,
    BartlettHann,
    Blackman,
    BlackmanHarris4Term92DbSidelobe,
    Connes,
    Flattop,
    Gauss { stddev: f32 },
    Hamming,
    Hann,
    KaiserBessel,
    Nuttall,
    Rectangle,
    Triangle,
    Tukey { p: f32 },
    PartialTukey { p: f32, start: f32, end: f32 },
    PunchoutTukey { p: f32, start: f32, end: f32 },
    /// A Tukey window with taper `p` (already divided by `parts`), tried on the whole block and
    /// then on halves, thirds and so on up to `parts` parts.
    SubdivideTukey { p: f32, parts: i32 },
    Welch,
}

impl Apodization {
    /// Fills `window` (its length is the block size) as `resize_buffers_` does.
    pub fn fill(&self, window: &mut [f32]) {
        match *self {
            Apodization::Bartlett => window::bartlett(window),
            Apodization::BartlettHann => window::bartlett_hann(window),
            Apodization::Blackman => window::blackman(window),
            Apodization::BlackmanHarris4Term92DbSidelobe => window::blackman_harris_4term_92db_sidelobe(window),
            Apodization::Connes => window::connes(window),
            Apodization::Flattop => window::flattop(window),
            Apodization::Gauss { stddev } => window::gauss(window, stddev),
            Apodization::Hamming => window::hamming(window),
            Apodization::Hann => window::hann(window),
            Apodization::KaiserBessel => window::kaiser_bessel(window),
            Apodization::Nuttall => window::nuttall(window),
            Apodization::Rectangle => window::rectangle(window),
            Apodization::Triangle => window::triangle(window),
            Apodization::Tukey { p } => window::tukey(window, p),
            Apodization::PartialTukey { p, start, end } => window::partial_tukey(window, p, start, end),
            Apodization::PunchoutTukey { p, start, end } => window::punchout_tukey(window, p, start, end),
            Apodization::SubdivideTukey { p, .. } => window::tukey(window, p),
            Apodization::Welch => window::welch(window),
        }
    }
}

/// C's `strtod` in the "C" locale, value only: skips white space, then converts the longest
/// prefix that is a number (decimal, hexadecimal, `inf`, `nan`), and gives 0 when there is
/// none. Decimal conversion is correctly rounded, as in glibc.
pub fn strtod(s: &[u8]) -> f64 {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let mut i = 0;
    while matches!(at(i), b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let negative = at(i) == b'-';
    if at(i) == b'-' || at(i) == b'+' {
        i += 1;
    }
    let sign = if negative { -1.0f64 } else { 1.0f64 };

    let lower = |k: usize| at(k).to_ascii_lowercase();
    if lower(i) == b'i' && lower(i + 1) == b'n' && lower(i + 2) == b'f' {
        return sign * f64::INFINITY;
    }
    if lower(i) == b'n' && lower(i + 1) == b'a' && lower(i + 2) == b'n' {
        return f64::NAN;
    }

    if at(i) == b'0' && lower(i + 1) == b'x' {
        if let Some(v) = hex_float(&s[i + 2..]) {
            return sign * v;
        }
        // "0x" with no hex digits after it is the number 0 followed by an 'x'
        return sign * 0.0;
    }

    // decimal: digits, optionally with a point, then optionally an exponent
    let start = i;
    let mut digits = 0;
    while at(i).is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if at(i) == b'.' {
        i += 1;
        while at(i).is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return 0.0;
    }
    if lower(i) == b'e' {
        let mut j = i + 1;
        if at(j) == b'-' || at(j) == b'+' {
            j += 1;
        }
        if at(j).is_ascii_digit() {
            while at(j).is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    // The prefix is ASCII and in the grammar Rust's parser accepts.
    let text = std::str::from_utf8(&s[start..i]).unwrap_or("0");
    sign * text.parse::<f64>().unwrap_or(0.0)
}

/// The part of a hexadecimal floating-point number after `0x`. None if there are no digits.
fn hex_float(s: &[u8]) -> Option<f64> {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let hex = |c: u8| (c as char).to_digit(16);
    let mut i = 0;
    let mut mantissa = 0u64;
    let mut sticky = false;
    let mut exponent = 0i64; // power of two to apply to `mantissa`
    let mut digits = 0;
    let mut seen_point = false;
    loop {
        let c = at(i);
        if c == b'.' && !seen_point {
            seen_point = true;
            i += 1;
            continue;
        }
        let Some(d) = hex(c) else { break };
        digits += 1;
        if mantissa >> 60 == 0 {
            mantissa = mantissa << 4 | u64::from(d);
            if seen_point {
                exponent -= 4;
            }
        } else {
            // no room left: the digit only matters for rounding
            sticky |= d != 0;
            if !seen_point {
                exponent += 4;
            }
        }
        i += 1;
    }
    if digits == 0 {
        return None;
    }
    if at(i).to_ascii_lowercase() == b'p' {
        let mut j = i + 1;
        let negative = at(j) == b'-';
        if at(j) == b'-' || at(j) == b'+' {
            j += 1;
        }
        if at(j).is_ascii_digit() {
            let mut e = 0i64;
            while at(j).is_ascii_digit() {
                e = (e * 10 + i64::from(at(j) - b'0')).min(1 << 20);
                j += 1;
            }
            exponent += if negative { -e } else { e };
        }
    }
    if mantissa == 0 {
        return Some(0.0);
    }
    // Normalise so that the top bit is set, fold the lost digits into the lowest bit, and let
    // the conversion to double round once.
    let shift = mantissa.leading_zeros();
    let mut m = mantissa << shift;
    exponent -= i64::from(shift);
    if sticky {
        m |= 1;
    }
    let value = m as f64;
    // Scale by the power of two in steps that cannot overflow on their own.
    let mut value = value;
    let mut e = exponent.clamp(-5000, 5000);
    while e != 0 {
        let step = e.clamp(-1000, 1000);
        value *= 2.0f64.powi(step as i32);
        e -= step;
    }
    Some(value)
}

/// `flac_min` on floats: `a < b ? a : b`, so a NaN in `a` selects `b`.
#[inline]
fn flac_min_f32(a: f32, b: f32) -> f32 {
    if a < b {
        a
    } else {
        b
    }
}

fn find(haystack: &[u8], from: usize, needle: u8) -> Option<usize> {
    haystack[from..].iter().position(|&c| c == needle).map(|p| p + from)
}

/// `FLAC__stream_encoder_set_apodization`: parses a specification, a list of window functions
/// separated by `;`. Unknown names and out-of-range parameters are skipped; if nothing is
/// left the result is `tukey(0.5)`. At most 32 windows are kept.
///
/// As in C, the `/` that separates the parameters of `partial_tukey`, `punchout_tukey` and
/// `subdivide_tukey` is looked for from the start of that item to the end of the whole string,
/// not just inside the item.
pub fn parse_apodization(specification: &str) -> Vec<Apodization> {
    // C works on a NUL-terminated string
    let spec = specification.as_bytes();
    let spec = &spec[..spec.iter().position(|&c| c == 0).unwrap_or(spec.len())];
    let mut apodizations: Vec<Apodization> = Vec::new();
    let mut pos = 0usize;

    loop {
        let s = find(spec, pos, b';');
        let n = s.unwrap_or(spec.len()) - pos;
        let rest = &spec[pos..];
        let is = |name: &[u8]| n == name.len() && rest.starts_with(name);
        let number_at = |offset: usize| strtod(spec.get(offset..).unwrap_or(&[]));

        if is(b"bartlett") {
            apodizations.push(Apodization::Bartlett);
        } else if is(b"bartlett_hann") {
            apodizations.push(Apodization::BartlettHann);
        } else if is(b"blackman") {
            apodizations.push(Apodization::Blackman);
        } else if is(b"blackman_harris_4term_92db") {
            apodizations.push(Apodization::BlackmanHarris4Term92DbSidelobe);
        } else if is(b"connes") {
            apodizations.push(Apodization::Connes);
        } else if is(b"flattop") {
            apodizations.push(Apodization::Flattop);
        } else if n > 7 && rest.starts_with(b"gauss(") {
            // FLAC__real stddev = (FLAC__real)strtod(specification+6, 0);
            let stddev = number_at(pos + 6) as f32;
            if f64::from(stddev) > 0.0 && f64::from(stddev) <= 0.5 {
                apodizations.push(Apodization::Gauss { stddev });
            }
        } else if is(b"hamming") {
            apodizations.push(Apodization::Hamming);
        } else if is(b"hann") {
            apodizations.push(Apodization::Hann);
        } else if is(b"kaiser_bessel") {
            apodizations.push(Apodization::KaiserBessel);
        } else if is(b"nuttall") {
            apodizations.push(Apodization::Nuttall);
        } else if is(b"rectangle") {
            apodizations.push(Apodization::Rectangle);
        } else if is(b"triangle") {
            apodizations.push(Apodization::Triangle);
        } else if n > 7 && rest.starts_with(b"tukey(") {
            let p = number_at(pos + 6) as f32;
            if f64::from(p) >= 0.0 && f64::from(p) <= 1.0 {
                apodizations.push(Apodization::Tukey { p });
            }
        } else if (n > 15 && rest.starts_with(b"partial_tukey(")) || (n > 16 && rest.starts_with(b"punchout_tukey(")) {
            let partial = rest.starts_with(b"partial_tukey(");
            // FLAC__int32 tukey_parts = (FLAC__int32)strtod(specification+14, 0);    (+15 for punchout)
            let tukey_parts = f64_to_i32(number_at(pos + if partial { 14 } else { 15 }));
            // const char *si_1 = strchr(specification, '/');
            let si_1 = find(spec, pos, b'/');
            // FLAC__real overlap = si_1?flac_min((FLAC__real)strtod(si_1+1, 0),0.99f):0.1f;    (0.2f for punchout)
            let overlap = match si_1 {
                Some(i) => flac_min_f32(number_at(i + 1) as f32, 0.99f32),
                None => {
                    if partial {
                        0.1f32
                    } else {
                        0.2f32
                    }
                }
            };
            // FLAC__real overlap_units = 1.0f/(1.0f - overlap) - 1.0f;
            let overlap_units = 1.0f32 / (1.0f32 - overlap) - 1.0f32;
            // const char *si_2 = strchr((si_1?(si_1+1):specification), '/');
            let si_2 = find(spec, si_1.map_or(pos, |i| i + 1), b'/');
            // FLAC__real tukey_p = si_2?(FLAC__real)strtod(si_2+1, 0):0.2f;
            let tukey_p = match si_2 {
                Some(i) => number_at(i + 1) as f32,
                None => 0.2f32,
            };

            if tukey_parts <= 1 {
                apodizations.push(Apodization::Tukey { p: tukey_p });
            } else if (apodizations.len() as u32).wrapping_add(tukey_parts as u32) < 32 {
                for m in 0..tukey_parts {
                    // start = m/(tukey_parts+overlap_units);
                    let start = m as f32 / (tukey_parts as f32 + overlap_units);
                    // end = (m+1+overlap_units)/(tukey_parts+overlap_units);
                    let end = ((m + 1) as f32 + overlap_units) / (tukey_parts as f32 + overlap_units);
                    apodizations.push(if partial {
                        Apodization::PartialTukey { p: tukey_p, start, end }
                    } else {
                        Apodization::PunchoutTukey { p: tukey_p, start, end }
                    });
                }
            }
        } else if n > 17 && rest.starts_with(b"subdivide_tukey(") {
            let parts = f64_to_i32(number_at(pos + 16));
            if parts > 1 {
                let si_1 = find(spec, pos, b'/');
                // FLAC__real p = si_1?(FLAC__real)strtod(si_1+1, 0):5e-1;
                let mut p = match si_1 {
                    Some(i) => number_at(i + 1) as f32,
                    None => 5e-1f64 as f32,
                };
                if p > 1.0f32 {
                    p = 1.0f32;
                } else if p < 0.0f32 {
                    p = 0.0f32;
                }
                apodizations.push(Apodization::SubdivideTukey { p: p / parts as f32, parts });
            }
        } else if is(b"welch") {
            apodizations.push(Apodization::Welch);
        }

        if apodizations.len() == MAX_APODIZATION_FUNCTIONS {
            break;
        }
        match s {
            Some(semicolon) => pos = semicolon + 1,
            None => break,
        }
    }

    if apodizations.is_empty() {
        apodizations.push(Apodization::Tukey { p: 0.5 });
    }
    apodizations
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strtod_prefixes() {
        assert_eq!(strtod(b"0.5)"), 0.5);
        assert_eq!(strtod(b"5e-1)"), 0.5);
        assert_eq!(strtod(b"  -2.25e+2xyz"), -225.0);
        assert_eq!(strtod(b".5"), 0.5);
        assert_eq!(strtod(b"5."), 5.0);
        assert_eq!(strtod(b"3)"), 3.0);
        assert_eq!(strtod(b"3/0.2/0.1)"), 3.0);
        assert_eq!(strtod(b"1e"), 1.0);
        assert_eq!(strtod(b"1e+"), 1.0);
        assert_eq!(strtod(b"1e5"), 100000.0);
        assert_eq!(strtod(b""), 0.0);
        assert_eq!(strtod(b")"), 0.0);
        assert_eq!(strtod(b"."), 0.0);
        assert_eq!(strtod(b"abc"), 0.0);
        assert_eq!(strtod(b"+7"), 7.0);
        assert_eq!(strtod(b"0,5"), 0.0);
        assert_eq!(strtod(b"1e400"), f64::INFINITY);
        assert_eq!(strtod(b"-inf"), f64::NEG_INFINITY);
        assert_eq!(strtod(b"Infinity"), f64::INFINITY);
        assert!(strtod(b"nan").is_nan());
        assert_eq!(strtod(b"0x1p-1"), 0.5);
        assert_eq!(strtod(b"0x.8"), 0.5);
        assert_eq!(strtod(b"0X1.8p1)"), 3.0);
        assert_eq!(strtod(b"0x"), 0.0);
        assert_eq!(strtod(b"0x10"), 16.0);
        assert_eq!(strtod(b"0x1.fffffffffffff8p0"), 2.0); // rounds to even
        assert_eq!(strtod(b"0.1"), 0.1);
        assert_eq!(strtod(b"0.30000000000000004"), 0.30000000000000004);
    }

    #[test]
    fn level_defaults() {
        assert_eq!(parse_apodization("tukey(5e-1)"), [Apodization::Tukey { p: 0.5 }]);
        assert_eq!(parse_apodization("subdivide_tukey(2)"), [Apodization::SubdivideTukey { p: 0.25, parts: 2 }]);
        assert_eq!(parse_apodization("subdivide_tukey(3)"), [Apodization::SubdivideTukey { p: 0.5 / 3.0, parts: 3 }]);
    }

    #[test]
    fn names_and_parameters() {
        let all = "bartlett;bartlett_hann;blackman;blackman_harris_4term_92db;connes;flattop;gauss(0.2);hamming;hann;kaiser_bessel;nuttall;rectangle;triangle;tukey(0.25);welch";
        let got = parse_apodization(all);
        assert_eq!(
            got,
            [
                Apodization::Bartlett,
                Apodization::BartlettHann,
                Apodization::Blackman,
                Apodization::BlackmanHarris4Term92DbSidelobe,
                Apodization::Connes,
                Apodization::Flattop,
                Apodization::Gauss { stddev: 0.2 },
                Apodization::Hamming,
                Apodization::Hann,
                Apodization::KaiserBessel,
                Apodization::Nuttall,
                Apodization::Rectangle,
                Apodization::Triangle,
                Apodization::Tukey { p: 0.25 },
                Apodization::Welch,
            ]
        );
        // unknown names, bad parameters and empty items are skipped
        assert_eq!(parse_apodization("foo;;gauss(0.6);tukey(2);hann"), [Apodization::Hann]);
        // nothing usable: the default
        assert_eq!(parse_apodization("foo"), [Apodization::Tukey { p: 0.5 }]);
        assert_eq!(parse_apodization(""), [Apodization::Tukey { p: 0.5 }]);
        // "tukey()" is too short to be looked at; "tukey(x)" parses as 0, which is allowed
        assert_eq!(parse_apodization("tukey()"), [Apodization::Tukey { p: 0.5 }]);
        assert_eq!(parse_apodization("tukey(x)"), [Apodization::Tukey { p: 0.0 }]);
        assert_eq!(parse_apodization("hann;tukey(1)"), [Apodization::Hann, Apodization::Tukey { p: 1.0 }]);
    }

    #[test]
    fn multiple_tukey() {
        let got = parse_apodization("partial_tukey(2)");
        // overlap 0.1: overlap_units = 1/0.9 - 1
        let units = 1.0f32 / (1.0f32 - 0.1f32) - 1.0f32;
        assert_eq!(
            got,
            [
                Apodization::PartialTukey { p: 0.2, start: 0.0, end: (1.0 + units) / (2.0 + units) },
                Apodization::PartialTukey { p: 0.2, start: 1.0 / (2.0 + units), end: (2.0 + units) / (2.0 + units) },
            ]
        );
        let got = parse_apodization("punchout_tukey(3/0.5/0.3)");
        assert_eq!(got.len(), 3);
        assert_eq!(got[1], Apodization::PunchoutTukey { p: 0.3, start: 1.0 / 4.0, end: 3.0 / 4.0 });
        // one part or fewer is a plain tukey with the given p
        assert_eq!(parse_apodization("partial_tukey(1/0.1/0.4)"), [Apodization::Tukey { p: 0.4 }]);
        // too many windows: the item is dropped as a whole
        assert_eq!(parse_apodization("partial_tukey(32)"), [Apodization::Tukey { p: 0.5 }]);
        assert_eq!(parse_apodization("partial_tukey(31)").len(), 31);
        assert_eq!(parse_apodization("hann;partial_tukey(31)"), [Apodization::Hann]);
        // subdivide_tukey with a taper, clamped to [0, 1] before dividing
        assert_eq!(parse_apodization("subdivide_tukey(4/2)"), [Apodization::SubdivideTukey { p: 0.25, parts: 4 }]);
        assert_eq!(parse_apodization("subdivide_tukey(1)"), [Apodization::Tukey { p: 0.5 }]);
    }

    #[test]
    fn slash_search_runs_past_the_item() {
        // The first item has no '/', so C finds the one in the second item and takes the
        // overlap from there.
        let got = parse_apodization("partial_tukey(2);punchout_tukey(2/0.5)");
        let Apodization::PartialTukey { end, .. } = got[0] else { panic!() };
        assert_eq!(end, (1.0f32 + 1.0) / (2.0f32 + 1.0));
        assert_eq!(got.len(), 4);
    }

    #[test]
    fn stops_at_32_windows() {
        let spec = vec!["hann"; 40].join(";");
        assert_eq!(parse_apodization(&spec).len(), 32);
    }
}
