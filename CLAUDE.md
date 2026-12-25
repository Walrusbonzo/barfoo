# barfoo: notes for Claude

A bit-perfect audio player in Rust: GTK 4 window, daemon, Android app, Windows port.
Write what is the case, without dates or history. Figures are for one thread, in multiples of real time.

## General rules

- No personal paths, names or devices in code or builds. `./check-personal.sh <files>` checks.
- Release builds with `./build.sh` (arguments go to cargo); a plain `cargo build --release` puts the home
  folder's path into the binary. `./package.sh` makes the archive to give away.
- FFmpeg is linked dynamically: a new major version needs a rebuild. Don't make it static, and don't add heavy
  crates without asking. External tools (`curl`, `ffmpeg`) are run through `config::tool`.
- Machine-specific settings live in `~/.config/barfoo/config` ([src/config.rs](src/config.rs)), edited in the Settings
  window ([src/ui/settings.rs](src/ui/settings.rs)), where new options go. `BARFOO_LIBRARY`, `BARFOO_DEVICE`,
  `BARFOO_RENDERER`, `BARFOO_ATMOS` and `BARFOO_OUTPUT` override them. Everything else is fixed in code.
- Files are read through `vfs::File`, `vfs::read`, `vfs::exists`, never `std::fs`, so that shares work.
- Keep the file headers of ported code and the `COPYING.*` files; all packages include them. `src/dts` is LGPL 2.1 or
  later, the rest isn't.

## Speed rules

- It must run on x86-64 with AVX-512 (Zen 4, the development machine), x86-64 with only AVX2 (Zen 2), and 64-bit ARM, large
  cores and small in-order ones. Never `target-cpu=native`: CPU-specific code is chosen at run time.
- Every fast path has a portable one beside it with the same results, and tests that compare them. Change them together.
  `BARFOO_DST`, `BARFOO_WAVPACK` (PCM only), `BARFOO_MLP`, `BARFOO_DTS` and `BARFOO_RENDER` set to `plain` force
  the portable code.
- 32-bit ARM with NEON (`thumbv7neon-linux-androideabi`) is for devices whose Android is 32-bit only. Its intrinsics aren't stable: `RUSTC_BOOTSTRAP=barfoo`
  is needed for that build alone, and ffmpeg-sys-next's Vulkan stand-in checks a size that only holds in 64 bits. `build-engine.sh` sees to both.
  - [neon.rs](src/flac/neon.rs) has the intrinsics of both kinds of ARM, so FLAC's predictors, DTS, Atmos and part of MLP are the same code. The long
    multiplications there are assembly: the compiler takes `vmull` and `vmlal` apart and is several times slower.
  - Assembly of its own: FLAC's and DTS's Rice codes ([rice32.rs](src/flac/rice32.rs)), CRC-16 where there is `vmull.p64`
    ([arm32.rs](src/flac/crc/arm32.rs)), the headphone filters, DST ([arm32.rs](src/dst/arm32.rs)), WavPack's predictors, codes and hybrid words
    ([arm32.rs](src/wavpack/arm32.rs), [words.rs](src/wavpack/arm32/words.rs)) and both DSD modes ([arm32.rs](src/wavpack/dsd/arm32.rs)). MLP has
    [arm32.rs](src/mlp/arm32.rs), with intrinsics. Encoders, checksums and MD5 are the portable code.
  - Bit readers there load a word for each code: shifting 64 bits takes several instructions.
  - Run its tests with `qemu-arm-static` and small process numbers (`unshare --user --pid --fork`), each run with a `TMPDIR` of its own. FFmpeg's
    own MLP decoder is wrong there in one of `random_streams_as_ffmpeg`'s streams.
- One thread per track in the converter, which runs a track per thread. Playback and streaming may use more (see Playback threads).
- No closures with vector instructions in a hot loop unless timed: whether they are inlined changes with unrelated code.
- On ARM ask `in_order` ([src/flac/cores.rs](src/flac/cores.rs)) which kind of core the thread is on, now and then. What suits one
  kind slows the other. Phones change their clock: compare cycles there, not times.
- What a Cortex-A55 does, measured, for assembly there:
  - Loads of 16 bytes and of register pairs hold up what comes next. Use 8-byte loads, `ld1` for a vector's upper half, and single loads.
  - A store across a multiple of 16 bytes costs 2.5 cycles instead of 1.
  - A loaded value takes 3 cycles to arithmetic, 2 to an address. Shifts by a constant take 2, by a register 1.
  - `madd`, shifts by a register and stores of pairs can't start together, nor can two whole-vector instructions, `ld1` or vector stores.
  - Tables and models foretell a loop's time only roughly. The orders in the `small.rs` files, `rice64.rs` and WavPack's `word!` are the best
    of thousands that ran on one: changing a line by hand easily costs 10%.
    [tools/order](tools/order/README.md) finds them: change what a loop does there.
- Asking `in_order` takes a microsecond: once a frame or batch (`in_order_lately` where that is too often), never for each partition.
- Not run on a Zen 2. The assembly hasn't been built or run on Windows.

## Who decodes what

| Area | barfoo | FFmpeg |
|---|---|---|
| FLAC | Decoder, encoder, tags ([src/flac](src/flac/mod.rs), [src/flacsrc.rs](src/flacsrc.rs)) | Takes Ogg, Matroska and MP4 apart |
| WavPack | Integer PCM, lossless and hybrid, and DSD, both ways ([src/wavpack](src/wavpack/mod.rs)) | Floating point; DSD to PCM |
| DST | Decoder, for SACD and DFF ([src/dst.rs](src/dst.rs)) | Only with `BARFOO_FFMPEG_DST`, and beyond 6 channels |
| MLP, TrueHD | Decoder ([src/mlp](src/mlp/mod.rs), [src/mlpsrc.rs](src/mlpsrc.rs)) | Cuts streams into access units |
| Dolby Atmos in TrueHD | Objects, metadata, renderer ([src/mlp/objects.rs](src/mlp/objects.rs), [src/atmos](src/atmos/mod.rs)) | None |
| DTS-HD Master Audio | Decoder ([src/dts](src/dts/mod.rs), [src/dtssrc.rs](src/dtssrc.rs)) | Takes packets out; decodes all other DTS |
| SACD, DVD-Audio, cue sheets | [src/sacd.rs](src/sacd.rs), [src/dvda.rs](src/dvda.rs), [src/cue.rs](src/cue.rs) | DSD to PCM |
| Blu-ray | Playlists and chapters, with libbluray ([src/bluray.rs](src/bluray.rs)) | Demuxes |
| DSD over DLNA | DSF made on the fly, 3.0 to 5.0 padded to 5.1 ([src/dsdpad.rs](src/dsdpad.rs)) | None |
| MP3 repair, ReplayGain | [src/mp3fix.rs](src/mp3fix.rs), [src/rg.rs](src/rg.rs) | Decodes |
| MP3 and AAC encoding | Drives it, in the process ([src/lossy.rs](src/lossy.rs)) | `libmp3lame`, `aac` |
| HDMI passthrough, Linux and Android | [src/spdif.rs](src/spdif.rs) | Makes the IEC 61937 bursts |
| Everything else | | Demuxes and decodes |

- Integer PCM is passed on unchanged, left-justified in i32 ([src/decode.rs](src/decode.rs)). Only lossy formats and DSD are
  converted.
- Adding folders picks up only the extensions in `AUDIO_EXTS` ([src/config.rs](src/config.rs)).

## Speed: first port → now

Made-up music. FLAC and WavPack include the MD5. Zen 4 is a 7800X3D, A76 runs at 2.96 GHz, A55 at 1.79 GHz.

**FLAC** (level 0 / 5 / 8)

| | Encode 16/44.1 | Encode 24/96 | Decode 16/44.1 | Decode 24/96 |
|---|---|---|---|---|
| Zen 4 | 3115 / 1715 / 738 → 3925 / 2626 / 1090 | 1064 / 668 / 296 → 1309 / 998 / 444 | 2955 / 2902 / 2894 → 3347 / 3207 / 3235 | 976 / 939 / 930 → 1084 / 1083 / 1075 |
| A76 | 928 / 409 / 124 → 1164 / 640 / 238 | 305 / 145 / 42 → 362 / 215 / 63 | 1256 / 1066 / 1058 → 1378 / 1186 / 1160 | 413 / 336 / 329 → 461 / 414 / 414 |
| A55 | 355 / 136 / 35 → 464 / 196 / 61 | 126 / 50 / 12 → 160 / 67 / 17 | 509 / 421 / 405 → 533 / 510 / 506 | 169 / 146 / 142 → 184 / 175 / 175 |

**WavPack PCM** (fast / normal / high / very high / extra; the first port already had AVX2 and NEON)

| | Encode 16/44.1 | Decode 16/44.1 |
|---|---|---|
| Zen 4 | 1100 / 964 / 858 / 787 / 37 → 2136 / 1723 / 1390 / 1190 / 51 | 1653 / 1429 / 1141 / 1047 / 1047 → 1727 / 1492 / 1190 / 1086 / 1101 |
| A76 | 270 / 240 / 170 / 116 / 6 → 478 / 404 / 217 / 171 / 7 | 415 / 368 / 182 / 131 / 145 → 618 / 519 / 301 / 230 / 243 |
| A55 | 112 / 93 / 58 / 37 / 2 → 202 / 140 / 84 / 62 / 2 | 174 / 126 / 60 / 42 / 47 → 216 / 164 / 116 / 86 / 96 |

| | Encode 24/96 | Decode 24/96 |
|---|---|---|
| Zen 4 | 445 / 396 / 357 / 330 / 20 → 761 / 702 / 591 / 512 / 26 | 750 / 655 / 519 / 478 / 493 → 793 / 681 / 536 / 494 / 526 |
| A76 | 100 / 89 / 71 / 50 / 3 → 199 / 164 / 97 / 77 / 3 | 181 / 162 / 82 / 59 / 70 → 265 / 225 / 133 / 103 / 117 |
| A55 | 45 / 37 / 25 / 17 / 1 → 85 / 58 / 37 / 28 / 1 | 75 / 56 / 27 / 19 / 23 → 92 / 71 / 51 / 38 / 45 |

Official `wavpack` with its assembly, Zen 4, 16-bit: encode 664 / 553 / 437 / 339 / 13, decode 1101 / 843 / 601 / 475.

**Hybrid WavPack** (stereo, fast / normal / high / very high; 320 kbps at 16/44.1, 900 at 24/96; decoding without MD5)

| 16/44.1 | Decode .wv | Decode with .wvc | Encode .wv | Encode both |
|---|---|---|---|---|
| Zen 4 | 774 / 718 / 629 / 596 → 1396 / 1222 / 1012 / 936 | 535 / 506 / 456 / 438 → 991 / 901 / 774 / 728 | 342 / 281 / 215 / 167 → 754 / 681 / 598 / 512 | 248 / 214 / 163 / 135 → 584 / 538 / 472 / 415 |
| A76 | 400 / 362 / 256 / 211 → 646 / 552 / 338 / 265 | 286 / 266 / 203 / 174 → 445 / 398 / 272 / 223 | 157 / 128 / 91 / 74 → 327 / 282 / 225 / 181 | 125 / 106 / 82 / 68 → 241 / 215 / 175 / 147 |
| A55 | 114 / 98 / 78 / 64 → 211 / 160 / 114 / 85 | 86 / 76 / 64 / 54 → 138 / 114 / 88 / 70 | 38 / 30 / 22 / 17 → 88 / 73 / 53 / 41 | 32 / 26 / 20 / 16 → 64 / 56 / 42 / 34 |

| 24/96 | Decode .wv | Decode with .wvc | Encode .wv | Encode both |
|---|---|---|---|---|
| Zen 4 | 337 / 315 / 281 / 266 → 604 / 538 / 446 / 412 | 238 / 228 / 206 / 197 → 434 / 400 / 343 / 324 | 200 / 160 / 118 / 89 → 366 / 326 / 284 / 241 | 163 / 136 / 103 / 80 → 302 / 278 / 250 / 215 |
| A76 | 174 / 159 / 113 / 94 → 278 / 241 / 150 / 118 | 123 / 116 / 90 / 78 → 180 / 165 / 117 / 97 | 100 / 76 / 55 / 43 → 170 / 144 / 113 / 89 | 77 / 62 / 48 / 38 → 119 / 106 / 89 / 74 |
| A55 | 51 / 43 / 35 / 29 → 91 / 70 / 51 / 38 | 38 / 34 / 29 / 24 → 58 / 49 / 39 / 31 | 28 / 19 / 13 / 10 → 48 / 39 / 27 / 21 | 24 / 17 / 12 / 9 → 37 / 31 / 23 / 18 |

**DSD in WavPack** (DSD64 stereo; official on Zen 4: decode 117 fast and 30 high, encode 215 and 31, without MD5)

| | Fast decode | Fast encode | High decode | High encode |
|---|---|---|---|---|
| Zen 4 | 152 → 313 | 243 → 376 | 36 → 145 | 34 → 68 |
| A76 | 109 → 164 | 88 → 156 | 20 → 42 | 17 → 30 |
| A55 | 42 → 52 | 33 → 55 | 7.2 → 11.5 | 6.1 → 10.0 |

**DST** (128-tap filters)

| | Stereo | 5.1 |
|---|---|---|
| Zen 4 | 22 → 128 | 7.1 → 37 |
| A76 | 8.9 → 26 | 3.0 → 10 |
| A55 | 3.6 → 6.6 | 0.8 → 3.2 |

**MLP** (FFmpeg's encoder: stereo 16/44.1, 5.1 24/96; disc-like, with every feature: stereo 48 kHz, 5.1 96 kHz)

| | Encoded stereo | Encoded 5.1 | Disc-like stereo | Disc-like 5.1 |
|---|---|---|---|---|
| Zen 4 | 962 → 3375 | 196 → 749 | 809 → 2700 | 125 → 617 |
| A76 | 480 → 1650 | 77 → 355 | 409 → 1260 | 60 → 262 |
| A55 | 158 → 425 | 31 → 94 | 132 → 330 | 20 → 73 |

**TrueHD** (worked out from cycles at full clock)

| | 5.1 48 kHz, noise | 7.1 48 kHz | 7.1 48 kHz, noise | 7.1 96 kHz |
|---|---|---|---|---|
| Zen 4 | 437 → 949 | 393 → 867 | 270 → 719 | 204 → 503 |
| A76 | 226 → 428 | 223 → 403 | 143 → 332 | 114 → 239 |
| A55 | 45 → 113 | 59 → 97 | 34 → 86 | 32 → 61 |

**Dolby Atmos** (16 channels, 48 kHz, decoding and rendering)

| | Objects only | 2.0 | 5.1 | 7.1.4 | Headphones |
|---|---|---|---|---|---|
| Zen 4 | 97 → 194 | 86 → 166 | 78 → 162 | 72 → 158 | 51 → 138 |
| A76 | 41 → 69 | 36 → 60 | 34 → 57 | 32 → 55 | 21 → 47 |
| A55 | 13 → 23 | 11 → 18 | 10 → 17 | 9 → 16 | 4.6 → 13 |

**DTS-HD Master Audio** (a real 7.1 clip with its core; made-up 7.1 and 2.0; FFmpeg on Zen 4: about 90 for the clip)

| | 7.1 24/48 clip | 7.1 24/96 | 7.1 24/192, two bands | 2.0 16/48, no core |
|---|---|---|---|---|
| Zen 4 | 138 → 557 | 69 → 216 | 35 → 110 | 1322 → 2560 |
| Zen 4, AVX2 only | 138 → 519 | 69 → 206 | 35 → 105 | 1322 → 2409 |
| Zen 4, portable code | 138 → 275 | 69 → 128 | 35 → 50 | 1322 → 2140 |
| A76 | 85 → 189 | 47 → 86 | 23 → 38 | 770 → 1150 |
| A55 | 24 → 44 | 12.6 → 20.5 | 6.0 → 10.0 | 196 → 292 |

**32-bit ARM** (A55 at 1.11 GHz, whole decoding; portable code → now; made-up music, 5.1 at 192 kHz where nothing else is said)

| FLAC | WavPack very high | WavPack hybrid | MLP | DTS-HD 7 channels | Atmos, 48 kHz: 7.1.4 / headphones | DST 5.1, decoder alone |
|---|---|---|---|---|---|---|
| 5.9 → 21 | 1.9 → 3.7 | 2.4 → 4.0 | 4.5 → 9.3 | 2.9 → 5.3 | 4.5 / 2.8 → 6.2 / 4.8 | 0.6 → 1.5 |

**Small 64-bit cores** (A55 at 1.11 GHz, whole decoding on one thread, made-up music at 192 kHz; one order for all cores → their own)

| FLAC stereo / 5.1 | WavPack very high, stereo / 5.1 | WavPack hybrid 5.1 | DST 5.1 (DSD64, to PCM) |
|---|---|---|---|
| 71 / 21 → 84 / 25 | 11.6 / 3.4 → 15.4 / 4.4 | 4.6 → 5.0 | 0.88 → 1.14 |

**DSD to PCM, playing on four threads** (A55 at 1.11 GHz, whole decoding)

| | DSD64 5.1, DST | DSD256 5.1, DSF | DSD256, WavPack high | DSD512, DSF | DSD512, WavPack fast | DSD512, WavPack high |
|---|---|---|---|---|---|---|
| 32-bit | 2.5 | 1.8 | 2.2 | 1.5 | 1.5 | 1.2 |

## Playback threads ([src/ahead.rs](src/ahead.rs), [src/spread.rs](src/spread.rs))

- The engine reads from `Ahead`: a thread that decodes up to 3 s ahead of the output. Once it is at the end the next track is opened (`prepare_next`), as
  that can take longer than the device's buffer lasts.
  `next` and `seek` wait for it. A seek must work after the end was decoded, as that is still to be heard.
- Heavy work is shared out over up to four threads by `spread`, only where `Decoder::spread` or `DsfStream::spread` was called: by the engine and
  the media server, never by the converter. What comes out must be the same with any number: `threads_change_nothing`, `dsd_threads_change_nothing`.
- DSD to PCM ([src/dsdpcm.rs](src/dsdpcm.rs)) has a decoder and a resampler for each channel, whatever the number of threads. With more channels
  than threads the stretch is cut into parts, so that no thread is idle.
- Where DSD is unpacked first, the next stretch is while the one before is converted (`convert_dsd`), as neither can use all threads all the time.
- DST frames and WavPack's DSD blocks are unpacked on several threads too; DST not where AVX2 does eight frames at once. After a seek WavPack
  begins with one thread's worth, so that sound comes soon.
- Everything else is decoded on the one thread.

## FLAC ([src/flac](src/flac/mod.rs))

| Part | Rust, all processors | x86-64 | ARM |
|---|---|---|---|
| MD5 | Hashing put off, so that it can go with other work (`md5::Deferred`) | Assembly | Assembly |
| MD5 together with | | Autocorrelation, fixed predictors' estimate and residual | Autocorrelation on large cores, up to 9 lags |
| `barfoo verify` | Eight files open at once | Hashed together, AVX2 or AVX-512VL | One by one |
| Autocorrelation and predictors | Pairs of channels | Left, right, mid and side together, AVX2 | Two and two, NEON |
| Residuals and partition sums | Input's range checked in one pass | AVX2, sums made with 16-bit residuals; AVX-512 VNNI for 24-bit | NEON |
| Fixed predictors' estimate | | AVX2, AVX-512 | NEON |
| Rice writer | Appends in groups | Assembly, two or four symbols at a time | Assembly, the next group prepared meanwhile |
| Rice reader | One bounds test a group | Compiled for AVX2, BMI and MOVBE | Assembly on small cores ([rice64.rs](src/flac/rice64.rs)), portable on large |
| Channels side by side | Plain loops | AVX2, eight rows at once with 3 to 8 channels | NEON, two channels |
| Undoing predictions | Plain loops | AVX2, two or four channels at once; AVX-512 for high orders in 24-bit | NEON, two channels |
| CRC-16 | Tables | Carry-less multiplication | PMULL |

- A port of libFLAC 1.5. Never use FFmpeg's FLAC codec, libFLAC, `flac` or `metaflac`.
- Seeks are exact to the sample. The first block's format counts, not the stream info's. A stream cut from a longer one keeps
  its frame numbers, so positions count from the first frame (`Flac::first`).
- `barfoo verify <files>` checks FLAC and WavPack against their MD5s.
- Time the encoder with `Encoder::new_seekable`: `Encoder::new` makes no MD5.
- No gain, don't add: AVX-512 MD5 for one stream, hand-written assembly for the LPC restore loop, VNNI for 16-bit residuals, loading
  a group ahead in ARM's Rice reader in Rust, MD5 woven into ARM's four-channel autocorrelation.

## WavPack ([src/wavpack](src/wavpack/mod.rs))

| Part | Rust, all processors | x86-64 | ARM |
|---|---|---|---|
| Predictors | All in one loop, each a frame behind the one before ([wave.rs](src/wavpack/wave.rs)) | Assembly main loop, AVX2 | NEON with `rdm`, on large cores; assembly on small ones, one predictor after the other ([small.rs](src/wavpack/arm/small.rs)) |
| Entropy reader | Table of codes | Assembly | Assembly |
| Entropy writer, stereo | Table of codes | Assembly, AVX2 and AVX-512 | Assembly |
| MD5 | FLAC's | Woven into the encoder's prediction loop | FLAC's assembly |
| Checksums and memory | Eight values at a time; blocks' memory kept | Same | Same |
| Extra mode | Likeliest presets trained eight at once | AVX2 | NEON on large cores |
| Hybrid, reading words | State in registers, code for each channel, no branch on a bit | Assembly: one refill a frame, classes from vectors | Assembly, the vectors' work spread over the next sample |
| Hybrid, encoding | All predictors' work for a frame at once (`Bank` in [hybrid.rs](src/wavpack/hybrid.rs)) | Whole frames in assembly, AVX2 (`frames_with`); mono in intrinsics | The same, NEON |
| Hybrid, noise shaping | One division a frame, exact only near a rounding edge ([shaping.rs](src/wavpack/shaping.rs)) | Compiled for AVX2; taken off in vectors | Portable |
| DSD fast, decoding | Pooled memory | Eight blocks, a lane each | Two blocks by turns, assembly |
| DSD fast, encoding | One multiplication for a table's start and share | Two blocks by turns, assembly | The same, on small cores |
| DSD high, decoding | Portable vector loop | Eight blocks, assembly, AVX2 or AVX-512 | Eight blocks, assembly |
| DSD high, encoding | Fast form only made when it could win | Both channels' filters beside the coder, assembly | The same |

- A port of WavPack 5.9.0. Files are those of `wavpack --no-threads` byte for byte; DSD's are those of `-m` for a DFF, but for the total
  length, which only the first block has. Floating point goes to FFmpeg, hybrid or not.
- Hybrid ([hybrid.rs](src/wavpack/hybrid.rs), [shaping.rs](src/wavpack/shaping.rs)): a lossy .wv, and a .wvc beside it that makes it lossless. Files are those of
  `-b<kbps>`, with or without `-c`, again but for the total length. Each word waits for the one before, as its limit follows the level; decoding uses the lossless predictors.
- Two values stored one by one and then loaded as a pair cost the hybrid loops up to half their time, and the compiler makes such loads by itself:
  hence `Level`, results passed by value, and `Lanes::pairs`. Look for it first when a change there makes them slow.
- The hybrid assembly does whole frames: with only parts of one in it the compiler moves all vectors through memory around them. It leaves silence, very long
  codes and the last bytes to the Rust loops; words of classes above 3 go to `Put` one frame at a time.
- Rare paths of the hybrid assembly (exact samples, classes above 3, many steps) hardly come up in music at usual bitrates: test with 1024 kbps and more, too.
- Where the .wvc is damaged or lacks a block, that block is lossy and noted as damage. A .wvc of another file is ignored.
- The official decoder silences lossy blocks that are louder than their header says, which happens where music stops; barfoo plays them.
- A .wv and its .wvc move, copy and are deleted together (`wavpack::existing_correction`). One with a .wvc never goes to a renderer as it is.
- The converter's `Settings::hybrid`; `BARFOO_HYBRID=320c` for `barfoo convert` (without the c: no .wvc). DSD becomes PCM then.
- Damaged blocks play as silence, so what follows keeps its time.
- A DSD track is listed as 8-bit at 352,800 Hz or more (`Track::is_dsd_wavpack`). The converter keeps DSD as DSD when the target is
  WavPack and bits, rate, channels and gain are left as they are ([src/dsdsrc.rs](src/dsdsrc.rs)); qualities above Normal take the high mode.
- Tests: `vectors_do_as_the_loops_do`, `same_words`, `reference_presets`, `reference_hybrid`, `damaged_corrections`, `vectors_encode_as_pairs_do`, `nothing_lost_is_as_lossless`,
  `usual_files_as_all_others`, `weights_as_the_exact_ones`, `reference_dsd`, `dsd_together_as_one_by_one`,
  `dsd_encoders_agree`. Run ARM's on a large and a small core.
- 32-bit ARM decodes eight blocks of the high mode at once, in assembly. Its filters stay in memory and shifting bytes out is a function of its own, as
  there are only sixteen vector registers.
- The order of ARM's DSD instructions comes from a search by a program: changing a line by hand easily costs 10%.
- No gain, don't add: AVX-512 for `wave::fan` or the PCM decoder, MD5 woven in on ARM; for hybrid files a fixed number of halvings, vectors for noise moved
  up when decoding (it is nearly always moved down); for DSD gathers, sixteen lanes, eight lanes
  for ARM's fast mode, vectors for one channel.
- Not tried on a real SACD or renderer.

## DST ([src/dst.rs](src/dst.rs))

| Part | Rust, all processors | x86-64 | ARM |
|---|---|---|---|
| Bit loop | Newest 16 bits from tables, the rest summed ahead from `Rows` | Assembly, AVX2: adds a row every fourth bit | Assembly, 32-bit multiplications; an order of its own for small cores from 3 channels on ([small.rs](src/dst/arm/small.rs)) |
| Several frames | One by one | Eight at once, in two AVX2 vectors or one AVX-512 vector (two halves for mono) ([many.rs](src/dst/many.rs)) | One by one |

- A change of filter replays the last 128 bits from the output, leaving the newest four for the bit loop. No separate sample history.
- On x86-64 the bit loop rounds filter lengths up to 16, 64 or 128 taps and skips the rest. Eight frames at once also have 32- and 96-tap paths.
  Mono batches update all 128 taps and keep that length across probability changes.
- In eight-frame batches, `add_rows` advances the predictions in place. Each vector reads eight sums ahead of where it writes.
- Mono and stereo assembly keep constant probabilities in registers. For eight frames, each channel skips lookups when all its lanes have
  constant tables. The other lookups read two 32-bit entries at once and the multiplication uses only the first.
- Ported from libdstdec. `DstFrames` is what playback, the converter and the DSF stream use.
- `cargo test dst::` compares all versions with fixed checksums. `barfoo dstbench <sacd.iso> [frames] [stereo|multi]` times real frames;
  its MD5 must not change.
- No gain, don't add: AVX-512 VNNI for one frame, two frames interleaved in scalar assembly, prefetching `Rows`.

## MLP and TrueHD ([src/mlp](src/mlp/mod.rs))

| Part | Rust, all processors | x86-64 (AVX2) | ARM |
|---|---|---|---|
| Residuals | From a register, refilled rarely | Assembly, a row read while an earlier one is predicted; AVX-512's registers | Assembly: the same on large cores; small ones read a block first |
| Predictors | Two channels in one loop, a version for each pair of orders | All channels in a vector, in that loop | Large cores in that loop, small ones two channels at a time |
| Matrices | Zeros skipped | Assembly up to 9 terms, intrinsics for 10 | Assembly |
| Noise | 64 bits at a time, only when used | Rust | Second kind in assembly |
| Checksum and output | Sixteen bytes a step | One pass with shift and range check | One pass |

- A port of the crate `truehd` 0.9.0 (Apache 2.0). FFmpeg's decoder is LGPL: run it as a check, never copy it.
- The largest set of up to 7.1 is decoded. The fourth substream is Atmos's (below). Passthrough stays FFmpeg's.
- A unit that can't be decoded is silence for its length, up to the next restart point, and is logged.
- A unit that comes again where streams were joined isn't heard twice (`End::again`). After a seek `Mlp::look_ahead` takes the time from
  later units, as FFmpeg's first may be 11 ms off.
- `Fast::columns` must begin at a whole cache line. Constants for the checksum must be `const`.
- On the A55 changing a line of assembly easily costs a lot: count cycles again.
- Tests: `random_streams_as_ffmpeg`, `random_truehd_as_ffmpeg`, `assembly_as_the_plain_loops`, `ffmpegs_files_come_back`.
- No gain, don't add: two substreams read in one loop, matrices over whole rows on ARM, larger tables on x86-64.
- Not tried on a real disc or the phone.

## Dolby Atmos ([src/atmos](src/atmos/mod.rs))

| Part | Rust, all processors | x86-64 | ARM |
|---|---|---|---|
| Fourth substream | Residuals from a register, channels in pairs | MLP's assembly (`fast::read_wide`) | MLP's assembly, two fours on large cores |
| Its matrices | A loop for each number of terms | AVX2 | NEON |
| Panner | Only the grid points an object reaches, no libm | AVX2 and FMA | NEON |
| Mixing and limiter | Samples converted once; limiter only shifts when nothing is loud | AVX2 | NEON |
| Headphone filters | Sum and difference: two filters instead of four | AVX2 and FMA | Assembly |

- Only rendered when the setting `atmos` (Settings > Outputs, the app's Player settings, `BARFOO_ATMOS`) names a layout of
  `atmos::LAYOUTS`. Off is the default, and stays bit for bit the ordinary channels. It counts for every output and the converter.
- Metadata is read by [src/mlp/oamd.rs](src/mlp/oamd.rs) (from the crate `oamd`). The renderer is barfoo's own, after ETSI TS 103 420 and
  ITU-R BS.2127-1; Dolby's isn't published. What no source tells is barfoo's choice: levels of surrounds and heights where
  they are folded down, divergence, a shortest fade of 32 samples.
- `Limiter` holds 4 ms back, so a read must give more than that. Seeks begin 0.25 s earlier, for the metadata.
- `config::with_atmos` turns it off for the disc probe, which must see the disc's channels.
- FLAC and AAC hold 8 channels: more are mixed to 7.1. ALSA refuses a layout with heights if the device's map has none.
- Vectors and plain code may differ by rounding here. Tests: `objects_by_all_ways`, `sums_as_the_plain_ones`, `filters_as_one_by_one`.
- Not tried: a real Atmos stream, speakers with heights, listening.

## DTS-HD Master Audio ([src/dts](src/dts/mod.rs))

| Part | Rust, all processors | x86-64 | ARM |
|---|---|---|---|
| Core's synthesis and LFE | Eight samples of a band at once, products in `f64`, which are exact (`Eight` in [fast.rs](src/dts/fast.rs)) | Intrinsics, AVX2 and AVX-512; the window makes two outputs from each load | The same in NEON, in whole numbers |
| Core's samples | Codes read several at a time, digits from tables, whole rows scaled at once, two bands predicted together | Compiled for AVX2, scaled by intrinsics | Scaled in NEON |
| Rice codes | Two to eight at a time, their length checked once a group | Assembly, two segments by turns when they have 128 samples or more ([x86.rs](src/dts/x86.rs)) | Portable |
| Predictors | A loop for each order | Intrinsics, up to eight channels of all sets at once: sums that move on, a loop for each two orders, AVX-512's registers | NEON, unrolled for each two orders with 7 or 8 channels |
| Joining two bands | One step after another | Intrinsics, AVX2: all steps at once for eight samples | The same in NEON |
| Output | Eight by eight, turned round | SSE2 | NEON |

- A port of the crates `karbon-audio` and `karbon-audio-lgpl` 0.3.6, after FFmpeg's decoder; FFmpeg's source may be followed here.
- Only for streams with a lossless part (`dtssrc::is_lossless`); any other kind goes back to FFmpeg. DTS:X objects aren't decoded.
- The core is decoded in fixed point, as the lossless part is the difference to it. Seeks begin `PREROLL` earlier.
- The last entries of `MOD64_A` and `MOD64_C` in tables.rs follow FFmpeg, not the crate.
- Tests: `two_rows_as_one_by_one`, `predictors_as_the_plain_ones`, `all_versions_agree`, `random_cores_as_ffmpeg`,
  `random_lossless_as_ffmpeg` (`BARFOO_DTS_ROUND` runs one round), `files_as_ffmpeg` (ignored; `BARFOO_DTS_FILES`). FFmpeg can't check more than two XXCH channels, or an LFE in core frames of 256 samples.
- Speed is measured on the decoder alone, on packets in memory.
- Predictors in vectors only look for clipping, and make a block again where there was some.
- Vectors must not be made in closures or `array::from_fn`: AVX2 was less than half as fast with them. Rice codes neither:
  a closure isn't compiled for BMI2.
- No gain, don't add: the synthesis' history in 32 bits; on 64-bit ARM FLAC's assembly for Rice codes; on ARM two segments' Rice codes by turns (assembly, three ways), a Rice loop for
  each parameter, `f64` for the synthesis. The window's loop there already keeps the multiplier busy.
- Not tried on a real disc or the phone.

## Tags ([src/tags.rs](src/tags.rs))

- Only the fields asked for change; what barfoo doesn't show stays, and so does the audio, byte for byte. FLAC is edited by
  `tags::edit_flac`; MP3, Ogg and MP4 with lofty ([src/tags/edit.rs](src/tags/edit.rs)); WavPack's APEv2 with lofty. FFmpeg rewrites
  only FLAC in Ogg, an MP4 whose index moves, and files that lose all tags.
- Files are replaced by a finished copy (`tags::replace`), or FLAC changed in place when the padding allows. Links stay links.
- Discs and formats without tags of their own use an XML beside the file ([src/metabase.rs](src/metabase.rs)).

## MP3 and AAC encoding ([src/lossy.rs](src/lossy.rs))

- Through FFmpeg's libraries, in the process. Never run `lame` or `ffmpeg` to encode.
- Android and Windows have LAME 4.1 inside libavcodec. A new version: `LAME=` in `android/native/build-deps.sh`; `version` and `SHA512` in
  [windows/ports/mp3lame](windows/ports/mp3lame/portfile.cmake). The Windows libraries have not been rebuilt with it.

## DLNA ([src/httpd.rs](src/httpd.rs), [src/profile.rs](src/profile.rs))

- `Server::choose` sends what the renderer's profile says it plays: the original file, else DSF, else WAV (`Profile::wav`). Without a
  profile, `untested_mime` and `UNTESTED_WAV` apply. Device quirks belong in a profile, not there.
- Profiles are JSON in `dlna-profiles/` beside `barfoo.db`, named by the device's UDN.
- A renderer reports PLAYING even when silent: only a listener's answer is certain (`heard`). Lost contact or a blocked port must never
  be recorded as an unsupported format.
- The window and the app share one format test ([src/formattest.rs](src/formattest.rs), `/api/test`). No track starts on the renderer meanwhile.

## Windows

- [src/output_windows.rs](src/output_windows.rs) stands in for [src/output.rs](src/output.rs): change their interface together. `Out::Hdmi` is WASAPI
  exclusive mode, `Out::PipeWire` shared mode.
- `windows\setup-deps.ps1` once, then `windows\build.ps1` (`test` runs the tests, `-DaemonOnly` leaves GTK out), `windows\package.ps1`.
- A symbolic icon GTK doesn't bundle needs an SVG in `windows/icons`.

## Android app ([android](android))

**Phone output** (`Out::Phone`): the engine publishes each track (`Server::publish_phone`) and names it in `/api/state`; the app's
`PhonePlayback` service plays it and posts `/api/phone/report`. High quality is the original file when Android plays it and it is at most
16-bit stereo, else FLAC; Low is LAME V4. A seek in an encoded stream is a new one with `?start=`.

**Player mode**: `EngineService` runs `barfoo daemon` on the device, shipped as `libbarfoo.so`, with the API on 127.0.0.1 only.

- Build: `android/native/build-deps.sh <abi>` once, `android/native/build-engine.sh <abi> [debug]`, then Gradle. ABIs: `arm64-v8a`, `armeabi-v7a`
  (32-bit devices; needs `rustup target add thumbv7neon-linux-androideabi`), `x86_64` (emulator). Needs rustup's toolchain in `~/.cargo/bin`.
- Release: `gradle assembleRelease`, then `android/native/sign-release.sh`. The user types the key's password; never ask for it. A debug
  build won't install over a release build.
- Output ([src/output_android.rs](src/output_android.rs)): System in stereo is AAudio. HDMI, and System with more channels, are played by the app's `AudioSink`
  through an `AudioTrack`, as a program without Java can't have several channels past the mixer, or IEC 61937. No USB bit-perfect mode.
  - [src/applink.rs](src/applink.rs) speaks with it over a local socket (`BARFOO_SINK`), each message answered, and names the ways to lay out the channels,
    best first; the app takes the first that Android plays. With too few speakers `convert::matrix` folds them.
  - Android says that it has a way past its mixer, not that it used it: a driver that refuses PCM isn't noticed. Never call PCM direct for sure.
  - Bitstreams are tried when the device lists the codec, and decoded when Android refuses (`Hdmi.refused`).
  - Before Android 12 more than 16 bits go out as float, which holds 24.
  - To test without an amp: on the rooted emulator bind-mount a `primary_audio_policy_configuration.xml` with an HDMI device over the vendor's and restart
    `audioserver`. Its driver refuses HDMI, so nothing really plays there past the mixer.
  - Not tried: a real HDMI device.
- Covers: `GET /api/art/<track id>`, the file as it is ([src/art.rs](src/art.rs), `of_track`): the folder's picture, on shares too, else the one in the track.
- Shares: [src/smb.rs](src/smb.rs) (libsmb2) and [src/nfs.rs](src/nfs.rs) (libnfs), pooled in [src/vfs.rs](src/vfs.rs). After a failed call never
  `smb2_disconnect_share`: destroy the context. NFS servers must accept ports above 1023 (`insecure`). Not on shares: Blu-ray folders,
  writing tags.
- The engine prints `barfoo: busy` and `barfoo: idle`; the service holds its locks only while busy. What the engine must react to goes
  through `remote::Wake`. Settings are changed in its file, then `POST /api/reload`.
- The app uses its own colours (Ui.kt): white text on the primary blue at 4.5:1 or better.
- The app has no screens for converting or tagging.
- **TV interface** ([Tv.kt](android/app/src/main/java/org/barfoo/remote/Tv.kt)): the main screen for a remote, in both modes, on devices that `television` takes
  for one or when chosen in the menu. Search, adding music and the folder picker have their own there ([TvScreens.kt](android/app/src/main/java/org/barfoo/remote/TvScreens.kt));
  the others are the phone's, made usable by [Controls.kt](android/app/src/main/java/org/barfoo/remote/Controls.kt).
  - `TvList` has the focus as a whole and moves its own mark, from where that is at each press: presses come faster than the screen is drawn.
  - In shared screens use `MainButton`, `LineButton` and `PlainButton`, not Material's, `Modifier.begin()` where the remote is to start, and
    `Modifier.remoteField()` on text fields, which otherwise keep the arrows.
  - Everything must be reachable from the menu (OK held, or the menu button). A button still held when a menu opens isn't for the menu.
- Media buttons: `Buttons` has Player mode's media session, told by the engine's `barfoo: now` lines (only what is new: `Session` in remote.rs).
  With the TV screen up it takes them itself.
- Try it on the emulator with `wm size 1920x1080`, `wm density 320` and `input keyevent DPAD_DOWN` and so on.
- FFmpeg must find libsoxr by relative paths, as it keeps its configure options.
- Emulator: the host is `10.0.2.2`. Running the arm64 engine there by hand needs `-C link-arg=-Wl,-rpath,<folder>`, and `barfoo convert` may
  crash in `libndk_translation.so` as it exits, after its files are finished.
- The 32-bit engine hasn't been run on a 32-bit Android: only its code, statically linked, on an A55 under Linux and in `qemu-arm-static`.
