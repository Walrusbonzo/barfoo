use super::*;

const NAMES: [&str; 8] = ["headphones", "2.0", "5.1", "7.1", "5.1.2", "5.1.4", "7.1.2", "7.1.4"];

fn object(place: [f32; 3]) -> Object {
    Object { gain: 1.0, place, ..Default::default() }
}

fn gains(r: &mut Renderer, o: Object) -> Gains {
    let sound = Sound { bed: None, from: o, to: o, start: 0, ramp: 0, fade: None, gains: [0.0; SPEAKERS], moving: false };
    r.gains(&sound, &o)
}

fn power(g: &Gains) -> f32 {
    g.iter().map(|g| g * g).sum()
}

#[test]
fn speakers_get_what_is_at_their_place() {
    for name in NAMES {
        let mut r = Renderer::new(name, 48000).unwrap();
        for (n, s) in r.speakers.clone().into_iter().enumerate().filter(|(_, s)| s.0 != LFE) {
            for snap in [false, true] {
                let g = gains(&mut r, Object { snap, ..object(s.1) });
                for (i, g) in g.iter().enumerate() {
                    assert!((g - (i == n) as u8 as f32).abs() < 1e-6, "{name} {n} {i} {g}");
                }
            }
        }
    }
    assert!(Renderer::new("9.1.6", 48000).is_none() && known("7.1.4") && !known(""));
}

/// Wherever an object is and however large, it is as loud, and it moves without jumps.
#[test]
fn power_stays_the_same() {
    for name in NAMES {
        let mut r = Renderer::new(name, 48000).unwrap();
        (r.flat, r.above) = (false, true);
        for size in [0.0, 0.01, 0.1, 0.3, 0.6, 1.0] {
            let mut before: Option<Gains> = None;
            for i in 0..=400 {
                let t = i as f32 / 200.0 - 1.0;
                let o = Object { size: [size, size, size / 2.0], ..object([t, (t * 2.0).sin(), t.abs()]) };
                let g = gains(&mut r, o);
                assert!((power(&g) - 1.0).abs() < 1e-3, "{name} {size} {t} {}", power(&g));
                if let Some(b) = before {
                    let jump = b.iter().zip(&g).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
                    assert!(jump < 0.05, "{name} {size} {t} {jump}\n{b:.3?}\n{g:.3?}");
                }
                before = Some(g);
            }
        }
        // From a point to a small object is no jump either.
        let at = [0.3, 0.2, 0.4];
        let (a, b) = (gains(&mut r, object(at)), gains(&mut r, Object { size: [0.002; 3], ..object(at) }));
        assert!(a.iter().zip(&b).all(|(a, b)| (a - b).abs() < 0.05), "{name} {a:?} {b:?}");
        // The largest is everywhere.
        let g = gains(&mut r, Object { size: [1.0; 3], ..object([0.0; 3]) });
        let count = r.speakers.iter().filter(|s| s.0 != LFE).count();
        assert!(g.iter().filter(|g| **g > 0.1).count() == count, "{name} {g:?}");
    }
}

#[test]
fn zones_warp_and_divergence() {
    let mut r = Renderer::new("7.1.4", 48000).unwrap();
    let heard = |r: &mut Renderer, o| gains(r, o).iter().enumerate().filter(|(_, g)| **g > 1e-4).map(|(n, _)| r.speakers[n].0).collect::<Vec<_>>();
    let back = [0.9, -0.9, 0.0];
    assert!(heard(&mut r, object(back)).contains(&5));
    assert_eq!(heard(&mut r, Object { zones: 1, ..object([1.0, -0.9, 0.0]) }), [10]);
    assert!(heard(&mut r, Object { zones: 4, ..object(back) }).iter().all(|id| [0, 1, 2, 12, 14].contains(id)));
    assert!(heard(&mut r, Object { zones: 5, ..object([0.0, 1.0, 0.0]) }).iter().all(|id| ![0, 1, 2].contains(id)));
    assert!(heard(&mut r, Object { above: false, ..object([0.2, 0.5, 1.0]) }).iter().all(|id| *id < 12));
    assert_eq!(heard(&mut r, Object { divergence: 1.0, ..object([0.0, 1.0, 0.0]) }), [0, 1]);
    // Nothing but the front of a stereo pair could be forbidden: then it is allowed.
    let mut stereo = Renderer::new("2.0", 48000).unwrap();
    assert!(power(&gains(&mut stereo, Object { zones: 5, ..object([0.0, 1.0, 0.0]) })) > 0.9);
    let mut r = Renderer::new("5.1", 48000).unwrap();
    assert_eq!(heard(&mut r, object([1.0, 0.0, 0.0])), [1, 5]);
    r.warp = true;
    assert_eq!(heard(&mut r, object([1.0, 0.0, 0.0])), [5]);
    // From outside the room: from its wall.
    let g = gains(&mut r, Object { outside: true, ..object([0.0, 0.1, 0.0]) });
    assert!((g[2] - 1.0).abs() < 1e-6);
}

/// Without objects, a bed for just these speakers comes out as it is.
#[test]
fn a_bed_is_exact() {
    let mut seed = 5u32;
    let mut columns = vec![[0i32; MAX_UNIT]; 8];
    for c in &mut columns {
        for v in c.iter_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *v = seed as i32 >> 8;
        }
    }
    let mut r = Renderer::new("7.1.4", 48000).unwrap();
    let mut out = vec![];
    // L R C LFE Ls Rs Lb Rb.
    r.render(&columns, 0xff, &[], 40, 40, &mut out);
    r.render(&columns, 0xff, &[], 40, 33, &mut out);
    let mut limiter = Limiter::default();
    assert_eq!(limiter.run(&mut out, 2.0, 12, 48000, true), 2.0);
    assert_eq!(out.len(), 73 * 12);
    for (i, row) in out.chunks_exact(12).enumerate() {
        for (to, from) in [(0, 0), (1, 1), (2, 2), (3, 3), (4, 6), (5, 7), (6, 4), (7, 5)] {
            assert_eq!(row[to] >> 8, columns[from][i % 40]);
        }
        assert_eq!(row[8..], [0; 4]);
    }
    // The same as ordinary channels in FFmpeg's order.
    let ids = [0, 1, 2, 3, 4, 5, 9, 10];
    let mut plain: Vec<i32> = (0..300).flat_map(|i| (0..8).map(move |c| (c * 1000 + i) << 8)).collect();
    r.channels(&ids, &mut plain, 0);
    limiter.run(&mut plain, 0.0, 12, 48000, true);
    assert!(plain.chunks_exact(12).enumerate().all(|(i, row)| (0..8).all(|c| row[c] >> 8 == c as i32 * 1000 + i as i32)));
}

/// An object that wanders arrives where and when the metadata has it, without clicks.
#[test]
fn objects_move_in_time() {
    let mut r = Renderer::new("5.1.4", 48000).unwrap();
    let columns = [[1 << 20; MAX_UNIT]; 2];
    let to = |at, ramp, place, gain| Update { at, ramp, objects: vec![Object { gain: 1.0, ..Default::default() }, Object { gain, ..object(place) }] };
    let mut out = vec![];
    let start = Metadata { bed: vec![3], warp: false, updates: vec![to(0, 0, [-1.0, 1.0, 0.0], 1.0)] };
    let wander = Metadata { updates: vec![to(70, 512, [1.0, 1.0, 0.0], 1.0), to(700, 0, [1.0, 1.0, 0.0], 0.0)], ..start.clone() };
    for unit in 0..30 {
        let m = match unit {
            1 => std::slice::from_ref(&start),
            2 => std::slice::from_ref(&wander),
            _ => &[],
        };
        r.render(&columns, 8, m, 40, 40, &mut out);
    }
    let v = |i: usize, c: usize| out[i * 10 + c] as f32 / 64.0 / (1 << 20) as f32;
    assert!((0..1200).all(|i| (v(i, 3) - 1.0).abs() < 1e-6));
    assert_eq!((v(39, 0), v(80, 0), v(149, 0), v(149, 1)), (0.0, 1.0, 1.0, 0.0));
    // In the middle of its way, in the middle speaker.
    assert!(v(150 + 256, 2) > 0.99 && v(150 + 512, 1) > 0.999 && v(779, 1) > 0.999, "{}", v(150 + 256, 2));
    assert!(v(150 + 512, 0).abs() < 1e-3 && v(780 + 32, 1).abs() < 1e-6);
    for i in 81..1200 {
        for c in 0..10 {
            assert!((v(i, c) - v(i - 1, c)).abs() < 0.04, "{i} {c}");
        }
    }
}

#[test]
fn the_limiter_only_does_what_it_must() {
    let rate = 48000;
    let wave = |i: usize, loud: f64| ((i as f64 * 0.13).sin() * loud * (1u32 << 29) as f64) as i32;
    let level = |i: usize| if (5000..6000).contains(&i) { 3.1 } else { 0.99 };
    let mut limiter = Limiter::default();
    let (mut out, mut at) = (vec![], 0);
    for piece in [1000, 1024, 7, 100, 3000, 1024, 1, 1024, 12000] {
        let mut data: Vec<i32> = (at..at + piece).flat_map(|i| [wave(i, level(i)), wave(i, 0.5)]).collect();
        let time = limiter.run(&mut data, at as f64 / rate as f64, 2, rate, at + piece == 19180);
        assert!((time - out.len() as f64 / 2.0 / rate as f64).abs() < 1e-9);
        out.extend(data);
        at += piece;
    }
    assert_eq!(out.len(), 2 * at);
    let plain = |i: usize, loud| ((wave(i, loud) + 32) >> 6) << 8;
    for i in (0..4800).chain(12100..at) {
        assert_eq!((out[2 * i], out[2 * i + 1]), (plain(i, 0.99), plain(i, 0.5)), "{i}");
    }
    let highest = out[10000..12000].iter().map(|v| v.unsigned_abs()).max().unwrap();
    assert!(highest > 0x7fff_0000 - 0x0100_0000 && highest < 1 << 31);
    // Both channels are turned down alike.
    let part = |i: usize| out[2 * i + 1] as f64 / plain(i, 0.5) as f64;
    assert!((part(5500) - 1.0 / 3.1).abs() < 0.02, "{}", part(5500));
}

/// Left is louder and earlier in the left ear, the front is alike in both and stays as it is, and
/// what is all around is about as loud as from speakers.
#[test]
fn ears_tell_directions() {
    for rate in [48000, 96000, 192000] {
        let hear = |place: [f32; 3]| {
            let mut r = Renderer::new("headphones", rate).unwrap();
            assert_eq!(r.chmap(), [0, 1]);
            let mut column = [[0; MAX_UNIT]];
            column[0][0] = 1 << 22;
            let m = Metadata { updates: vec![Update { at: 0, ramp: 0, objects: vec![object(place)] }], ..Default::default() };
            let mut out = vec![];
            r.render(&[[0; MAX_UNIT]], 0, &[m], 160, 160, &mut out);
            out.clear();
            r.render(&column, 0, &[], 160, 160, &mut out);
            for _ in 0..4 {
                r.render(&[[0; MAX_UNIT]], 0, &[], 160, 160, &mut out);
            }
            let ear = |e: usize| out.iter().skip(e).step_by(2).map(|v| *v as f64 / 64.0 / (1 << 22) as f64).collect::<Vec<_>>();
            [ear(0), ear(1)]
        };
        let energy = |v: &[f64]| v.iter().map(|v| v * v).sum::<f64>();
        let first = |v: &[f64]| v.iter().enumerate().max_by(|a, b| a.1.abs().total_cmp(&b.1.abs())).unwrap().0 as f64 / rate as f64;
        let [l, r] = hear([-1.0, 0.0, 0.0]);
        assert!(energy(&l) > 4.0 * energy(&r), "{} {}", energy(&l), energy(&r));
        let late = first(&r) - first(&l);
        assert!((0.0005..0.0009).contains(&late), "{late}");
        let [a, b] = hear([1.0, 0.0, 0.0]);
        assert!(a == r && b == l);
        let [l, r] = hear([0.0, 1.0, 0.0]);
        // Nearly half, as the filters let little through at the very top.
        assert!(l == r && (energy(&l) - 0.48).abs() < 0.03, "{}", energy(&l));
        for place in [[0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [-1.0, 1.0, 0.0], [1.0, -1.0, 1.0]] {
            let [l, r] = hear(place);
            let sum = energy(&l) + energy(&r);
            assert!((0.5..2.6).contains(&sum), "{place:?} {sum}");
            // The bass is in both ears.
            assert!((l.iter().sum::<f64>() / r.iter().sum::<f64>() - 1.0).abs() < 0.2, "{place:?}");
        }
    }
}

/// Units lost while a sound fades from one speaker to another: it arrives, and no further.
#[test]
fn fades_end_where_they_should() {
    let mut r = Renderer::new("5.1.4", 48000).unwrap();
    let columns = [[1 << 20; MAX_UNIT]; 1];
    let to = |at, ramp, x| Update { at, ramp, objects: vec![Object { gain: 1.0, snap: true, ..object([x, 1.0, 0.0]) }] };
    let m = |u| Metadata { bed: vec![], warp: false, updates: vec![u] };
    let mut out = vec![];
    r.render(&columns, 0, &[m(to(0, 0, -1.0))], 40, 40, &mut out);
    r.render(&columns, 0, &[m(to(20, 64, 1.0))], 40, 40, &mut out);
    r.pass(1280);
    r.render(&columns, 0, &[], 40, 40, &mut out);
    assert!(!r.sounds[0].moving);
    assert_eq!(r.sounds[0].gains[..2], [0.0, 1.0]);
}
