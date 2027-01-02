# barfoo: notes for Claude

A bit-perfect audio player in Rust: GTK 4 window, daemon, Android app, ports to Windows and macOS.
Write what is the case, without dates or history. Figures are for one thread.

## General rules

- No personal paths, names or devices in code or builds. `./check-personal.sh <files>` checks.
- Release builds with `./build.sh` (arguments go to cargo); a plain `cargo build --release` puts the home
  folder's path into the binary. `./package.sh` makes the archive to give away.
- Of FFmpeg only libavcodec and libavutil are linked, for lossy codecs ([FFMPEG.md](FFMPEG.md)), dynamically: a new major version needs a rebuild. Don't make them static, and don't add heavy
  crates without asking. Only [src/avcodec.rs](src/avcodec.rs), [src/lossy.rs](src/lossy.rs) and [src/speakers.rs](src/speakers.rs) know their types. Use `config::tool` for `curl` and for `ffmpeg` in tests.
- Machine-specific settings live in `~/.config/barfoo/config` ([src/config.rs](src/config.rs)), edited in the Settings
  window ([src/ui/settings.rs](src/ui/settings.rs)), where new options go. `BARFOO_LIBRARY`, `BARFOO_DEVICE`,
  `BARFOO_RENDERER`, `BARFOO_ATMOS`, `BARFOO_THREADED` and `BARFOO_OUTPUT` override them. Everything else is fixed in code.
- Files are read through `vfs::File`, `vfs::read`, `vfs::exists`, never `std::fs`, so that shares work.
- Loops over samples that the compiler can make vectors of go through `vectors!` ([src/vectors.rs](src/vectors.rs)): it compiles them for AVX2 too and chooses at run time.
- [tools/ffmpeg-audio.txt](tools/ffmpeg-audio.txt) lists the decoders in the FFmpeg of the packages for Windows, macOS and Android. A reader that hands out another codec needs its decoder there.
- The tests of ALAC, TTA, Monkey's Audio, TAK, WMA Lossless and DTS compare with the `ffmpeg` program through [src/alac/tests/ffmpeg.rs](src/alac/tests/ffmpeg.rs): one run for many streams. `asidedata=delete` there keeps
  FFmpeg from mixing DTS in stereo by a matrix meant for more channels.
- Keep the file headers of ported code and the `COPYING.*` files; all packages include them, Android's as copies in `android/app/src/main/assets/licenses`. LGPL 2.1 or later: `src/dts`, `src/ape`, `src/tak` (but its `crc.rs`), `src/demux/tak.rs`, `src/demux/ape.rs`, `src/wmal`,
  `src/dsdpcm/filter.rs`, `src/spdif/burst.rs`, and `design.rs`, `plan.rs` and `stages.rs` in `src/soxr`. `src/alac` is under Apple's Apache 2.0. The rest isn't.

## Speed rules

- It must run on x86-64 with AVX-512 (Zen 4, the development machine), x86-64 with only AVX2 (Zen 2), and 64-bit ARM, large
  cores and small in-order ones. Never `target-cpu=native` in what is given away or timed: CPU-specific code is chosen at run time.
  Only `windows\build-native.ps1` uses it, for the PC it runs on.
- Every fast path has a portable one beside it with the same results, and tests that compare them. Change them together.
  `BARFOO_DST`, `BARFOO_WAVPACK` (PCM only), `BARFOO_MLP`, `BARFOO_DTS`, `BARFOO_RENDER`, `BARFOO_SOXR`, `BARFOO_DSD` (DSD to PCM), `BARFOO_ALAC`, `BARFOO_TTA`, `BARFOO_APE`,
  `BARFOO_TAK` and `BARFOO_WMAL` set to `plain` force the portable code.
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
- One thread per track in the converter, which runs a track per thread ([src/crew.rs](src/crew.rs) measures how many are fastest, each format against itself). Playback and streaming may use more (see Playback threads).
- No closures with vector instructions in a hot loop unless timed: whether they are inlined changes with unrelated code.
- On ARM ask `core` ([src/flac/cores.rs](src/flac/cores.rs)) which kind of core the thread is on, now and then: `A55`, `A510`, `A715`, `X3` or `Large` for
  all others, as the A76. What suits one kind slows another; `in_order` is true for the first two. Tests of code that differs run in `on_all_cores`. Phones change their clock: compare cycles there, not times.
- What a Cortex-A55 does, measured, for assembly there:
  - Loads of 16 bytes and of register pairs hold up what comes next. Use 8-byte loads, `ld1` for a vector's upper half, and single loads.
  - A store across a multiple of 16 bytes costs 2.5 cycles instead of 1.
  - A loaded value takes 3 cycles to arithmetic, 2 to an address. Shifts by a constant take 2, by a register 1.
  - `madd`, shifts by a register and stores of pairs can't start together, nor can two whole-vector instructions, `ld1` or vector stores.
  - Tables and models foretell a loop's time only roughly. The orders in the `small.rs` files, `ahead.rs`, `rice64.rs` and WavPack's `word!` are the best
    of thousands that ran on one, those in files with `a510` in their names on an A510: changing a line by hand easily costs 10%.
    [tools/order](tools/order/README.md) finds them: change what a loop does there. [tools/order/x86](tools/order/README.md) does the same for the resampler's loops on x86-64.
- What a Cortex-A510 does, measured:
  - It starts three simple instructions a cycle, one of them a multiplication. A vector load and one of a general register can't start together.
  - Whole vectors load as fast as halves, two a cycle, but across a multiple of 32 bytes cost 2 more. `ld1` into a vector's upper half takes 4 cycles.
  - Vector stores that aren't aligned to 16 bytes cost 4 to 5 cycles.
  - Vector arithmetic takes 3 cycles, sums of products 4. It does two whole vectors a cycle, but one `sqrdmlah`; `sadalp` and `sabal` take two or more.
  - Code for the A55 suits it better than that for large cores.
- On an A715, X3 or A510 SVE's `sdot` of 16 bits into 64 does four times what a `fmla` of `f64` does. Loading a pair that was
  only just stored costs an A715 30 cycles.
- The codecs are the same code on every system: the processor decides, not the system. Only `core` needs Linux or Android; on a Mac it always says `Large`, so Apple silicon runs the A76's code.
- Asking `core` takes a microsecond: once a frame or batch (`core_lately` where that is too often), never for each partition.
- Intel's processors have code of their own where `slow_vpmulld` ([src/flac/cores.rs](src/flac/cores.rs)) says so. What a Broadwell (AVX2, no AVX-512) does, measured:
  - `vpmulld` takes 10 cycles and two steps, `vpmaddwd` and `vpmuldq` 5 and one. Shifts of 32-bit lanes by a vector (`vpsllvd` and the like) are three
    steps, of 64-bit lanes one. Variable blends take the one port for shuffles twice.
  - `lzcnt` takes 3 cycles (AMD's 1) and waits for the register it writes to: give each chain a register of its own.
  - Floating-point additions take one port, FMA two: a sum of products is faster fused.
  - Loops of more than about 1000 instructions no longer come from its cache of decoded ones, and run at 2.5 a cycle instead of 4.
- `barfoo bench` times all codecs on made-up music, in every build and on every target ([src/bench.rs](src/bench.rs)): `barfoo bench wavpack` only some,
  `--plain` the portable code beside them, `--core n` on that core (phones: a small and a large one), `--seconds n` for each line.
  Compare builds with the usual LTO: without it what isn't assembly is up to twice as slow. On Android run `libbarfoo.so bench` with a `TMPDIR` it can write to.
- The streams it decodes are made by `made.rs` in [src/mlp](src/mlp/made.rs), [src/dts](src/dts/made.rs) and [src/dst](src/dst/made.rs), which the tests share: a change
  there changes the figures. MLP and TrueHD also have an encoder of barfoo's own for them ([encoder.rs](src/mlp/made/encoder.rs)).
- All tests pass on a Zen 4 and a Zen 2. On Windows the x86-64 assembly passes its tests with AVX2, but not run there with AVX-512.

## Who decodes what

| Area | barfoo | FFmpeg |
|---|---|---|
| WAV, AIFF, W64 | PCM playback, seeking, tags ([src/pcm.rs](src/pcm.rs), [src/demux/riff.rs](src/demux/riff.rs)) | Decodes ADPCM and other lossy kinds |
| FLAC | Decoder, encoder, tags ([src/flac](src/flac/mod.rs), [src/flacsrc.rs](src/flacsrc.rs)) | None |
| WavPack | Integer PCM, lossless and hybrid, and DSD, both ways. Floating-point decoding. PCM in Matroska ([src/wavpack/packets.rs](src/wavpack/packets.rs)). [Probe](src/wavpack/mod.rs), [APEv2 tags and covers](src/tags/ape.rs) | None |
| ALAC, TTA, Monkey's Audio, TAK, WMA Lossless | Decoders ([src/alac.rs](src/alac.rs), [src/tta.rs](src/tta.rs), [src/ape.rs](src/ape.rs), [src/tak.rs](src/tak.rs), [src/wmal.rs](src/wmal.rs)) | None |
| DSF and DFF | Playback, lossless conversion, seeking and probes ([src/dsdfile.rs](src/dsdfile.rs)), ID3v2 text and pictures ([src/tags/id3.rs](src/tags/id3.rs)), a DFF's own notes | None |
| DST | Decoder, for SACD and DFF ([src/dst.rs](src/dst.rs)), up to 6 channels | None |
| MLP, TrueHD | Decoder ([src/mlp](src/mlp/mod.rs), [src/mlpsrc.rs](src/mlpsrc.rs)) | None |
| Dolby Atmos in TrueHD | Objects, metadata, renderer ([src/mlp/objects.rs](src/mlp/objects.rs), [src/atmos](src/atmos/mod.rs)) | None |
| DTS-HD Master Audio | Decoder ([src/dts](src/dts/mod.rs), [src/dtssrc.rs](src/dtssrc.rs)) | Decodes all other DTS |
| MP3, AAC, AC-3, E-AC-3, Vorbis, Opus, Speex, Musepack, WMA | Files, tags, pictures, exact starts and ends ([src/demux](src/demux/mod.rs)) | Decodes ([src/avcodec.rs](src/avcodec.rs)) |
| Containers: MP4, Matroska, Ogg, MPEG-TS, ASF and those of each format | [Demuxers](src/demux/mod.rs) | None |
| SACD, DVD-Audio, cue sheets | [src/sacd.rs](src/sacd.rs), [src/dvda.rs](src/dvda.rs), [src/cue.rs](src/cue.rs). SACD frames go by their area's clock | None |
| DVD-Video | Titles, chapters, streams, frames and LPCM ([src/dvdv.rs](src/dvdv.rs)); refuses CSS | Decodes AC-3, DTS and MPEG |
| Both kinds of DVD | Sectors read ahead, ISO 9660 folders, the kind of an image, LPCM ([src/dvd.rs](src/dvd.rs)) | None |
| Blu-ray | Playlists and chapters with libbluray ([src/bluray.rs](src/bluray.rs)); takes the clips apart itself ([stream.rs](src/bluray/stream.rs)), unpacks LPCM, joins the clips ([src/bdsrc.rs](src/bdsrc.rs)) | Decodes AC-3, E-AC-3 and DTS without a lossless part |
| DSD to PCM | [96-tap filter](src/dsdpcm/filter.rs), one float sample per DSD byte | None |
| Sample rate changes | A port of [libsoxr](src/soxr.rs), linear phase, 28-bit by default | None |
| DSD over DLNA | DSF made on the fly, 3.0 to 5.0 padded to 5.1 ([src/dsdpad.rs](src/dsdpad.rs)) | None |
| MP3 repair, ReplayGain | [src/mp3fix.rs](src/mp3fix.rs), [src/rg.rs](src/rg.rs), filters in [loudness.rs](src/rg/loudness.rs) | Decodes |
| MKA from the converter | FLAC's encoder, and the file ([src/mux/mka.rs](src/mux/mka.rs)) | None |
| MKA of the original track | Cuts songs at TrueHD's major syncs, nothing converted ([src/original.rs](src/original.rs)) | None |
| MP3 and AAC encoding | Prepares planar PCM, drives the encoders ([src/lossy.rs](src/lossy.rs)) and writes the files ([src/mux](src/mux/mod.rs)) | `libmp3lame`, `aac` |
| HDMI passthrough | [IEC 61937 bursts](src/spdif/burst.rs) | None |

- Integer PCM is passed on unchanged, left-justified in i32 ([src/decode.rs](src/decode.rs)). Only lossy formats and DSD are
  converted.
- Adding folders picks up only the extensions in `AUDIO_EXTS` ([src/config.rs](src/config.rs)).

## Speed

How many times as fast barfoo is, on one thread and one core, with up to 10 seconds from the middle of real tracks of up to five albums (Clips) for each
format. This is the baseline: a change that makes any of it slower needs a reason.

- FLAC, WavPack, DST, MLP, TrueHD and DTS-HD decoding are against FFmpeg 9.1's decoders with their assembly, which gave the same samples for every
  clip but one: FFmpeg's 32-bit ARM decoder is wrong for `mlp-24.88.2.6ch-5`. Without MD5; DSD stays DSD.
- Encoding, WavPack with its .wvc and Dolby Atmos are not compared with FFmpeg, but with the first version of barfoo that did them.
- Zen 4 is a Ryzen 7 7800X3D, Zen 2 an Epyc 7K62, Broadwell a Xeon E5-2696 v4 with Windows. X3, A715 and A510 are the cores of a Tensor G3, A76 and A55 those
  of a Snapdragon 860. The last two columns are the 32-bit engine on the same cores.
- [tools/bench/speeds.tsv](tools/bench/speeds.tsv) has the range over the clips and the multiples of real time. [README.md](README.md) has the geometric mean of each table: update it with them.
- Not in these tables: ALAC, TTA, Monkey's Audio, TAK, WMA Lossless, the resampler, and anything on a Mac.
- The skill `benchmark` ([SKILL.md](.claude/skills/benchmark/SKILL.md)) measures and updates all this; only on real music, never on made-up streams.

**FLAC decoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 16/44.1 1.0 | 3 | 3.4 | 3.2 | 2.6 | 1.6 | 1.7 | 1.7 | 1.5 | 1.9 | 1.3 | 1.4 |
| 16/44.1 2.0 | 5 | 3.5 | 3.2 | 2.1 | 2.7 | 2.2 | 2.1 | 2.4 | 3.1 | 1.6 | 2.5 |
| 16/44.1 4.0 | 5 | 3.4 | 3.1 | 2.1 | 2.8 | 2.3 | 2.2 | 2.3 | 3.0 | 1.5 | 2.6 |
| 16/44.1 5.1 | 5 | 3.2 | 3.2 | 2.1 | 2.4 | 2.0 | 1.9 | 2.3 | 3.1 | 1.4 | 2.5 |
| 16/48 2.0 | 5 | 3.5 | 3.2 | 2.2 | 2.7 | 2.2 | 2.1 | 2.4 | 3.2 | 1.6 | 2.5 |
| 16/48 5.1 | 5 | 3.4 | 3.1 | 2.1 | 2.6 | 2.1 | 2.0 | 2.4 | 3.2 | 1.5 | 2.5 |
| 16/96 2.0 | 5 | 4.0 | 3.1 | 2.3 | 3.0 | 2.6 | 2.5 | 2.5 | 3.2 | 1.7 | 2.6 |
| 16/96 5.1 | 3 | 3.6 | 3.2 | 2.2 | 2.6 | 2.1 | 2.1 | 2.5 | 3.2 | 1.5 | 2.7 |
| 16/192 2.0 | 2 | 3.6 | 2.9 | 2.1 | 2.8 | 2.5 | 2.4 | 2.2 | 2.8 | 1.5 | 2.3 |
| 24/44.1 2.0 | 5 | 2.8 | 2.6 | 2.2 | 2.3 | 2.1 | 2.2 | 2.3 | 2.9 | 1.7 | 2.5 |
| 24/44.1 4.0 | 5 | 2.6 | 2.4 | 2.1 | 2.4 | 2.3 | 2.3 | 2.4 | 3.2 | 1.8 | 2.8 |
| 24/44.1 5.0 | 4 | 2.8 | 2.6 | 2.2 | 2.3 | 2.2 | 2.2 | 2.6 | 3.5 | 1.8 | 3.0 |
| 24/44.1 5.1 | 5 | 2.6 | 2.4 | 2.1 | 2.2 | 2.1 | 2.1 | 2.6 | 3.4 | 1.8 | 2.9 |
| 24/44.1 7.1 | 4 | 2.7 | 2.5 | 2.2 | 2.3 | 2.1 | 2.3 | 2.7 | 3.4 | 1.8 | 2.9 |
| 24/48 2.0 | 5 | 2.7 | 2.5 | 2.2 | 2.3 | 2.2 | 2.1 | 2.3 | 2.8 | 1.7 | 2.5 |
| 24/48 4.0 | 5 | 2.7 | 2.5 | 2.2 | 2.3 | 2.2 | 2.3 | 2.5 | 3.3 | 1.8 | 2.8 |
| 24/48 5.0 | 5 | 3.0 | 2.8 | 2.4 | 2.3 | 2.1 | 2.2 | 2.6 | 3.4 | 1.7 | 2.6 |
| 24/48 5.1 | 5 | 2.7 | 2.5 | 2.2 | 2.2 | 2.1 | 2.2 | 2.6 | 3.3 | 1.7 | 2.7 |
| 24/48 7.1 | 5 | 3.0 | 2.8 | 2.3 | 2.4 | 2.3 | 2.4 | 2.7 | 3.3 | 1.7 | 2.6 |
| 24/88.2 2.0 | 5 | 3.0 | 2.8 | 2.3 | 2.4 | 2.2 | 2.3 | 2.3 | 2.8 | 1.8 | 2.4 |
| 24/88.2 4.0 | 5 | 2.8 | 2.6 | 2.2 | 2.6 | 2.5 | 2.6 | 2.3 | 3.2 | 1.8 | 2.7 |
| 24/88.2 5.0 | 5 | 3.0 | 2.8 | 2.4 | 2.3 | 2.2 | 2.2 | 2.4 | 3.2 | 1.6 | 2.4 |
| 24/88.2 5.1 | 5 | 3.0 | 2.8 | 2.3 | 2.6 | 2.5 | 2.5 | 2.6 | 3.4 | 1.8 | 2.7 |
| 24/96 1.0 | 5 | 2.8 | 2.8 | 2.6 | 2.3 | 2.4 | 1.6 | 1.7 | 2.0 | 1.0 | 1.0 |
| 24/96 2.0 | 5 | 3.0 | 2.8 | 2.2 | 2.4 | 2.2 | 2.3 | 2.2 | 2.7 | 1.7 | 2.3 |
| 24/96 4.0 | 5 | 3.0 | 2.7 | 2.3 | 2.5 | 2.4 | 2.6 | 2.3 | 3.2 | 1.9 | 2.7 |
| 24/96 5.0 | 5 | 3.0 | 2.9 | 2.4 | 2.4 | 2.3 | 2.3 | 2.4 | 3.2 | 1.6 | 2.5 |
| 24/96 5.1 | 5 | 2.9 | 2.7 | 2.2 | 2.4 | 2.3 | 2.3 | 2.5 | 3.3 | 1.7 | 2.6 |
| 24/96 7.1 | 2 | 3.0 | 2.8 | 2.3 | 2.4 | 2.3 | 2.5 | 2.9 | 3.5 | 1.8 | 2.9 |
| 24/176.4 2.0 | 5 | 2.8 | 2.7 | 2.2 | 2.1 | 2.0 | 2.1 | 2.2 | 2.6 | 1.6 | 2.2 |
| 24/176.4 5.1 | 2 | 3.1 | 2.9 | 2.4 | 2.3 | 2.2 | 2.4 | 3.1 | 3.8 | 1.7 | 2.9 |
| 24/192 2.0 | 5 | 3.1 | 2.8 | 2.3 | 2.3 | 2.2 | 2.4 | 2.4 | 3.0 | 1.8 | 2.5 |
| 24/192 4.0 | 5 | 2.9 | 2.7 | 2.3 | 2.5 | 2.3 | 2.4 | 2.7 | 3.6 | 1.9 | 3.0 |
| 24/192 5.1 | 5 | 2.8 | 2.6 | 2.2 | 2.3 | 2.2 | 2.3 | 2.9 | 3.8 | 1.8 | 3.1 |
| 24/352.8 2.0 | 5 | 2.8 | 2.8 | 2.2 | 2.4 | 2.1 | 2.2 | 1.9 | 2.3 | 1.5 | 1.9 |
| 24/352.8 5.1 | 3 | 3.1 | 2.8 | 2.4 | 2.4 | 2.2 | 2.4 | 3.1 | 3.9 | 1.8 | 3.1 |
| 32/44.1 2.0 | 3 | 1.3 | 1.5 | 1.3 | 1.6 | 1.5 | 1.4 | 1.4 | 1.4 | 1.0 | 1.0 |
| 32/48 7.1 | 5 | 3.0 | 2.8 | 2.3 | 2.3 | 2.2 | 2.3 | 2.9 | 3.5 | 1.8 | 2.7 |
| 32/96 5.1 | 2 | 2.9 | 2.7 | 2.3 | 2.3 | 2.2 | 2.4 | 3.0 | 3.8 | 1.8 | 3.0 |

**WavPack decoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 16/44.1 2.0, fast | 5 | 2.4 | 2.4 | 2.1 | 2.0 | 2.2 | 2.3 | 2.2 | 2.5 | 1.9 | 2.7 |
| 16/44.1 2.0, normal | 5 | 2.6 | 2.6 | 2.4 | 2.1 | 2.2 | 2.3 | 2.5 | 2.7 | 1.8 | 2.7 |
| 16/44.1 2.0, high | 5 | 3.2 | 3.1 | 2.7 | 2.0 | 2.1 | 2.1 | 2.7 | 2.8 | 2.0 | 2.7 |
| 16/44.1 2.0, very high | 5 | 3.6 | 3.4 | 3.0 | 2.0 | 2.0 | 2.1 | 2.8 | 2.9 | 1.9 | 2.7 |
| 24/48 2.0, fast | 5 | 2.3 | 2.4 | 2.1 | 2.0 | 2.1 | 2.2 | 2.1 | 2.5 | 1.9 | 2.6 |
| 24/48 2.0, normal | 5 | 2.6 | 2.6 | 2.4 | 2.1 | 2.2 | 2.2 | 2.5 | 2.7 | 1.9 | 2.7 |
| 24/48 2.0, high | 5 | 3.1 | 3.1 | 2.5 | 2.0 | 2.1 | 2.2 | 2.8 | 2.9 | 2.1 | 2.7 |
| 24/48 2.0, very high | 5 | 3.5 | 3.4 | 2.8 | 1.9 | 2.1 | 2.1 | 2.9 | 3.0 | 2.0 | 2.7 |
| 24/48 5.1, fast | 5 | 1.8 | 1.9 | 1.6 | 1.4 | 1.6 | 1.7 | 1.7 | 2.0 | 1.6 | 1.9 |
| 24/48 5.1, normal | 5 | 2.1 | 2.1 | 1.8 | 1.5 | 1.6 | 1.7 | 1.9 | 2.1 | 1.6 | 2.0 |
| 24/48 5.1, high | 5 | 2.6 | 2.6 | 2.1 | 1.6 | 1.7 | 1.8 | 2.2 | 2.4 | 1.7 | 2.1 |
| 24/48 5.1, very high | 5 | 3.0 | 2.9 | 2.4 | 1.5 | 1.7 | 1.8 | 2.3 | 2.5 | 1.8 | 2.3 |
| 24/88.2 2.0, as found | 4 | 2.6 | 2.7 | 2.4 | 2.1 | 2.2 | 2.3 | 2.4 | 2.7 | 2.0 | 2.7 |
| 24/96 2.0, fast | 5 | 2.3 | 2.4 | 2.1 | 1.9 | 2.0 | 2.2 | 2.1 | 2.5 | 1.9 | 2.6 |
| 24/96 2.0, normal | 5 | 2.6 | 2.6 | 2.4 | 2.1 | 2.2 | 2.2 | 2.5 | 2.7 | 1.9 | 2.7 |
| 24/96 2.0, high | 5 | 3.0 | 3.1 | 2.5 | 2.0 | 2.0 | 2.2 | 2.8 | 2.9 | 2.1 | 2.7 |
| 24/96 2.0, very high | 5 | 3.5 | 3.4 | 2.8 | 1.9 | 2.1 | 2.1 | 2.9 | 3.0 | 2.0 | 2.7 |
| 24/96 5.1, fast | 5 | 1.8 | 1.8 | 1.5 | 1.4 | 1.5 | 1.7 | 1.6 | 1.9 | 1.5 | 1.9 |
| 24/96 5.1, normal | 5 | 2.0 | 2.0 | 1.8 | 1.5 | 1.6 | 1.7 | 1.9 | 2.1 | 1.6 | 2.0 |
| 24/96 5.1, high | 5 | 2.5 | 2.6 | 2.0 | 1.6 | 1.7 | 1.8 | 2.2 | 2.3 | 1.7 | 2.1 |
| 24/96 5.1, very high | 5 | 3.0 | 2.9 | 2.3 | 1.5 | 1.7 | 1.8 | 2.3 | 2.5 | 1.7 | 2.2 |
| 24/192 2.0, fast | 5 | 2.3 | 2.4 | 2.1 | 2.0 | 2.1 | 2.2 | 2.1 | 2.5 | 1.9 | 2.6 |
| 24/192 2.0, normal | 5 | 2.6 | 2.6 | 2.4 | 2.1 | 2.2 | 2.2 | 2.5 | 2.7 | 1.9 | 2.7 |
| 24/192 2.0, high | 5 | 3.1 | 3.2 | 2.5 | 2.0 | 2.1 | 2.2 | 2.8 | 2.9 | 2.1 | 2.7 |
| 24/192 2.0, very high | 5 | 3.5 | 3.4 | 2.8 | 1.9 | 2.1 | 2.1 | 2.9 | 3.0 | 2.0 | 2.7 |
| 24/192 2.0, as found | 1 | 3.6 | 3.5 | 2.9 | 1.9 | 2.1 | 2.1 | 3.0 | 3.0 | 2.0 | 2.8 |
| DSD64 2.0, fast | 5 | 2.6 | 2.7 | 2.4 | 2.1 | 2.0 | 1.8 | 1.4 | 1.4 | 3.9 | 4.4 |
| DSD64 2.0, high | 5 | 5.3 | 5.3 | 4.5 | 2.9 | 2.4 | 2.3 | 1.6 | 1.6 | 2.3 | 2.3 |
| DSD64 2.0, as found | 5 | 4.5 | 4.5 | 3.9 | 2.6 | 2.3 | 2.1 | 1.6 | 1.6 | 2.6 | 2.6 |
| DSD64 5.1, fast | 5 | 2.4 | 2.7 | 2.3 | 1.9 | 1.8 | 1.6 | 1.2 | 1.2 | 3.6 | 3.6 |
| DSD64 5.1, high | 5 | 4.2 | 4.3 | 3.7 | 2.5 | 2.1 | 2.0 | 1.5 | 1.5 | 2.2 | 2.2 |
| DSD128 2.0, fast | 5 | 2.6 | 2.7 | 2.2 | 2.0 | 1.9 | 1.7 | 1.3 | 1.4 | 3.8 | 4.3 |
| DSD128 2.0, high | 5 | 5.4 | 5.4 | 4.5 | 2.9 | 2.4 | 2.3 | 1.7 | 1.7 | 2.4 | 2.3 |
| DSD128 2.0, as found | 1 | 5.1 | 5.2 | 4.4 | 2.8 | 2.3 | 2.2 | 1.6 | 1.6 | 2.3 | 2.3 |
| DSD256 2.0, fast | 5 | 2.5 | 2.9 | 2.5 | 2.1 | 2.0 | 1.8 | 1.4 | 1.4 | 4.0 | 4.4 |
| DSD256 2.0, high | 5 | 5.1 | 5.2 | 4.4 | 2.8 | 2.3 | 2.2 | 1.6 | 1.6 | 2.3 | 2.3 |
| DSD256 2.0, as found | 1 | 5.1 | 5.2 | 4.4 | 2.8 | 2.3 | 2.2 | 1.6 | 1.6 | 2.3 | 2.3 |
| 16/44.1 2.0, hybrid fast | 5 | 2.7 | 2.7 | 2.0 | 2.0 | 2.1 | 2.2 | 3.0 | 3.0 | 1.7 | 2.4 |
| 16/44.1 2.0, hybrid normal | 5 | 2.8 | 2.7 | 2.3 | 2.0 | 2.1 | 2.2 | 3.2 | 3.1 | 1.7 | 2.4 |
| 16/44.1 2.0, hybrid high | 5 | 3.2 | 3.2 | 2.5 | 2.0 | 2.1 | 2.2 | 3.3 | 3.1 | 1.8 | 2.5 |
| 16/44.1 2.0, hybrid very high | 5 | 3.6 | 3.4 | 2.8 | 1.9 | 2.0 | 2.1 | 3.3 | 3.1 | 1.8 | 2.6 |
| 24/96 2.0, hybrid fast | 5 | 3.0 | 3.0 | 2.3 | 1.9 | 2.0 | 2.2 | 3.1 | 3.0 | 1.7 | 2.4 |
| 24/96 2.0, hybrid normal | 5 | 3.1 | 3.2 | 2.5 | 2.0 | 2.1 | 2.2 | 3.3 | 3.1 | 1.7 | 2.5 |
| 24/96 2.0, hybrid high | 5 | 3.3 | 3.6 | 2.6 | 2.0 | 2.1 | 2.2 | 3.4 | 3.2 | 1.9 | 2.6 |
| 24/96 2.0, hybrid very high | 5 | 3.7 | 3.9 | 2.7 | 1.9 | 2.1 | 2.1 | 3.5 | 3.2 | 1.9 | 2.6 |

**DST decoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| DSD64 2.0 | 5 | 7.6 | 5.9 | 4.8 | 2.7 | 2.7 | 3.1 | 2.5 | 2.1 | 3.0 | 3.9 |
| DSD64 5.0 | 5 | 5.7 | 5.0 | 4.2 | 3.0 | 3.3 | 3.1 | 3.4 | 3.2 | 2.8 | 3.9 |
| DSD64 5.1 | 5 | 6.4 | 5.3 | 4.5 | 2.9 | 3.2 | 3.1 | 4.2 | 4.0 | 2.8 | 4.4 |

**MLP decoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 24/44.1 2.0 | 1 | 3.2 | 3.2 | 3.3 | 4.2 | 4.2 | 4.4 | 2.9 | 4.2 | 2.7 | 2.3 |
| 24/44.1 4.0 | 5 | 3.5 | 3.5 | 3.5 | 4.6 | 4.4 | 4.8 | 2.9 | 3.9 | 2.5 | 2.1 |
| 24/44.1 5.0 | 5 | 2.9 | 2.9 | 2.9 | 3.8 | 3.6 | 4.0 | 2.7 | 3.5 | 2.4 | 2.0 |
| 24/44.1 5.1 | 5 | 3.6 | 3.4 | 3.1 | 4.4 | 4.1 | 3.9 | 2.7 | 3.8 | 2.3 | 1.9 |
| 24/48 4.0 | 5 | 3.3 | 3.3 | 3.3 | 4.4 | 4.2 | 4.5 | 2.9 | 3.8 | 2.6 | 2.1 |
| 24/48 5.0 | 4 | 2.9 | 3.0 | 2.9 | 3.8 | 3.7 | 4.1 | 2.6 | 3.3 | 2.4 | 1.9 |
| 24/48 5.1 | 5 | 3.8 | 3.4 | 3.1 | 4.8 | 4.2 | 3.9 | 2.7 | 3.6 | 2.4 | 1.8 |
| 24/88.2 4.0 | 5 | 3.5 | 3.7 | 3.7 | 4.5 | 4.5 | 4.7 | 3.1 | 4.2 | 2.6 | 2.0 |
| 24/88.2 5.1 | 5 | 4.0 | 3.7 | 3.5 | 5.4 | 4.4 | 4.2 | 2.9 | 4.1 | 2.4 | 1.8 |
| 24/96 2.0 | 3 | 3.6 | 3.6 | 3.6 | 4.6 | 4.6 | 5.3 | 3.3 | 4.6 | 2.7 | 2.3 |
| 24/96 4.0 | 5 | 3.1 | 3.1 | 3.3 | 4.2 | 4.2 | 4.5 | 3.1 | 4.0 | 2.5 | 2.0 |
| 24/96 5.0 | 5 | 3.5 | 3.3 | 3.3 | 4.4 | 4.0 | 4.2 | 2.9 | 3.8 | 2.4 | 1.9 |
| 24/96 5.1 | 5 | 4.0 | 3.7 | 3.5 | 5.3 | 4.4 | 4.2 | 3.0 | 4.1 | 2.4 | 1.9 |
| 24/176.4 2.0 | 4 | 4.8 | 4.3 | 4.1 | 6.0 | 5.6 | 6.2 | 3.8 | 4.8 | 2.7 | 2.1 |
| 24/192 2.0 | 5 | 4.7 | 4.3 | 4.1 | 6.0 | 5.7 | 6.0 | 3.8 | 4.7 | 2.6 | 2.2 |

**TrueHD decoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 24/48 5.0 | 1 | 3.6 | 3.4 | 3.4 | 4.1 | 4.0 | 4.6 | 3.0 | 4.3 | 2.8 | 2.3 |
| 24/48 5.1 | 5 | 3.5 | 3.4 | 3.4 | 4.5 | 4.4 | 4.6 | 3.1 | 4.2 | 2.6 | 1.9 |
| 24/48 7.1 | 5 | 3.5 | 3.3 | 3.4 | 4.2 | 4.3 | 4.1 | 3.3 | 4.2 | 2.7 | 2.1 |
| 24/96 5.1 | 5 | 3.8 | 3.6 | 3.6 | 4.8 | 4.5 | 4.6 | 3.1 | 4.3 | 2.4 | 1.8 |
| 24/96 7.1 | 1 | 4.3 | 3.9 | 3.8 | 5.7 | 5.0 | 4.4 | 3.7 | 5.2 | 2.8 | 2.2 |

**DTS-HD Master Audio decoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 16/48 5.1 | 3 | 3.6 | 3.2 | 2.3 | 3.1 | 2.6 | 2.5 | 2.1 | 1.9 | 2.2 | 1.8 |
| 24/48 4.0 | 1 | 3.4 | 3.2 | 2.4 | 3.0 | 2.7 | 2.4 | 2.0 | 1.9 | 2.0 | 1.6 |
| 24/48 5.0 | 1 | 3.5 | 2.9 | 2.2 | 3.0 | 2.5 | 2.3 | 2.0 | 1.8 | 2.0 | 1.7 |
| 24/48 5.1 | 5 | 3.6 | 3.1 | 2.3 | 3.0 | 2.5 | 2.3 | 2.0 | 1.9 | 2.1 | 1.7 |
| 24/48 7.1 | 2 | 3.7 | 3.2 | 2.4 | 3.1 | 2.6 | 2.4 | 2.0 | 1.9 | 2.0 | 1.6 |
| 24/96 2.0 | 2 | 3.4 | 2.8 | 2.1 | 2.9 | 2.2 | 2.3 | 2.0 | 2.0 | 1.8 | 1.5 |
| 24/96 4.0 | 2 | 4.2 | 3.6 | 2.4 | 3.4 | 2.8 | 2.4 | 2.1 | 2.0 | 2.1 | 1.8 |
| 24/96 5.0 | 1 | 3.6 | 3.1 | 2.1 | 2.9 | 2.4 | 2.2 | 1.8 | 1.8 | 1.8 | 1.7 |
| 24/96 5.1 | 5 | 3.8 | 3.4 | 2.3 | 3.4 | 2.7 | 2.4 | 2.0 | 2.0 | 2.2 | 1.8 |
| 24/96 7.1 | 1 | 4.3 | 3.6 | 2.5 | 3.6 | 2.8 | 2.6 | 2.1 | 2.0 | 2.2 | 1.7 |
| 24/192 2.0 | 1 | 4.1 | 3.4 | 2.4 | 2.3 | 1.9 | 2.0 | 1.7 | 1.9 | 2.0 | 1.6 |
| 24/192 4.0 | 5 | 4.6 | 4.0 | 2.7 | 2.6 | 2.2 | 2.0 | 1.8 | 1.9 | 2.4 | 1.9 |
| 24/192 5.1 | 5 | 4.6 | 4.0 | 2.7 | 2.7 | 2.2 | 2.1 | 1.8 | 1.9 | 2.5 | 2.0 |

**FLAC encoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 16/44.1 2.0, level 0 | 5 | 1.3 | 1.2 | 1.2 | 1.3 | 1.4 | 1.3 | 1.2 | 1.3 | 1.1 | 1.1 |
| 16/44.1 2.0, level 5 | 5 | 1.6 | 1.4 | 1.5 | 1.7 | 1.8 | 1.7 | 1.4 | 1.5 | 1.0 | 1.0 |
| 16/44.1 2.0, level 8 | 5 | 1.5 | 1.4 | 1.5 | 1.7 | 1.6 | 1.9 | 1.7 | 1.7 | 0.9 | 1.0 |
| 24/96 2.0, level 0 | 5 | 1.2 | 1.2 | 1.2 | 1.3 | 1.3 | 1.3 | 1.2 | 1.3 | 1.1 | 1.1 |
| 24/96 2.0, level 5 | 5 | 1.5 | 1.3 | 1.3 | 1.6 | 1.8 | 1.6 | 1.3 | 1.3 | 1.0 | 1.0 |
| 24/96 2.0, level 8 | 5 | 1.4 | 1.3 | 1.3 | 1.9 | 1.9 | 1.6 | 1.9 | 1.3 | 1.0 | 1.0 |
| 24/96 5.1, level 0 | 5 | 1.2 | 1.2 | 1.2 | 1.2 | 1.3 | 1.3 | 1.1 | 1.2 | 1.1 | 1.1 |
| 24/96 5.1, level 5 | 5 | 1.3 | 1.3 | 1.2 | 1.4 | 1.6 | 1.5 | 1.2 | 1.3 | 1.0 | 1.0 |
| 24/96 5.1, level 8 | 5 | 1.4 | 1.3 | 1.3 | 1.7 | 1.8 | 1.5 | 1.8 | 1.3 | 1.0 | 1.0 |
| 24/192 2.0, level 0 | 5 | 1.2 | 1.2 | 1.2 | 1.3 | 1.3 | 1.3 | 1.2 | 1.3 | 1.1 | 1.1 |
| 24/192 2.0, level 5 | 5 | 1.5 | 1.3 | 1.3 | 1.6 | 1.7 | 1.6 | 1.3 | 1.4 | 1.0 | 1.0 |
| 24/192 2.0, level 8 | 5 | 1.4 | 1.4 | 1.3 | 1.8 | 1.8 | 1.5 | 1.7 | 1.3 | 1.0 | 1.0 |

**WavPack encoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 16/44.1 2.0, fast | 5 | 1.9 | 1.9 | 1.3 | 1.7 | 1.6 | 1.7 | 1.7 | 1.9 | 1.0 | 1.0 |
| 16/44.1 2.0, normal | 5 | 1.8 | 1.7 | 1.2 | 1.5 | 1.4 | 1.6 | 1.5 | 1.8 | 1.0 | 1.0 |
| 16/44.1 2.0, high | 5 | 1.6 | 1.6 | 1.2 | 1.3 | 1.3 | 1.2 | 1.4 | 1.9 | 1.0 | 1.0 |
| 16/44.1 2.0, very high | 5 | 1.5 | 1.5 | 1.2 | 1.6 | 1.5 | 1.5 | 2.6 | 2.4 | 1.0 | 1.0 |
| 16/44.1 2.0, extra | 5 | 1.6 | 1.5 | 1.2 | 1.2 | 1.2 | 1.2 | 1.4 | 1.8 | 1.0 | 1.0 |
| 24/96 2.0, fast | 5 | 1.8 | 1.8 | 1.3 | 1.7 | 1.5 | 1.6 | 1.7 | 1.8 | 1.1 | 1.0 |
| 24/96 2.0, normal | 5 | 1.8 | 1.7 | 1.2 | 1.5 | 1.4 | 1.5 | 1.5 | 1.8 | 1.0 | 1.0 |
| 24/96 2.0, high | 5 | 1.6 | 1.6 | 1.2 | 1.3 | 1.3 | 1.2 | 1.4 | 1.9 | 1.0 | 1.0 |
| 24/96 2.0, very high | 5 | 1.5 | 1.6 | 1.1 | 1.6 | 1.4 | 1.5 | 2.5 | 2.3 | 1.0 | 1.0 |
| 24/96 2.0, extra | 5 | 1.6 | 1.5 | 1.2 | 1.2 | 1.2 | 1.2 | 1.4 | 1.8 | 1.0 | 1.0 |
| 24/96 5.1, fast | 5 | 1.4 | 1.4 | 1.2 | 1.4 | 1.4 | 1.4 | 1.5 | 1.5 | 1.0 | 1.0 |
| 24/96 5.1, normal | 5 | 1.4 | 1.4 | 1.1 | 1.3 | 1.3 | 1.3 | 1.3 | 1.5 | 1.0 | 1.0 |
| 24/96 5.1, high | 5 | 1.3 | 1.4 | 1.1 | 1.2 | 1.2 | 1.1 | 1.2 | 1.6 | 1.0 | 1.0 |
| 24/96 5.1, very high | 5 | 1.3 | 1.3 | 1.1 | 1.4 | 1.3 | 1.5 | 2.5 | 2.1 | 1.0 | 1.0 |
| 24/192 2.0, fast | 5 | 1.8 | 1.8 | 1.3 | 1.7 | 1.5 | 1.6 | 1.7 | 1.9 | 1.1 | 1.0 |
| 24/192 2.0, normal | 5 | 1.8 | 1.8 | 1.2 | 1.5 | 1.4 | 1.5 | 1.5 | 1.8 | 1.0 | 1.0 |
| 24/192 2.0, high | 5 | 1.6 | 1.7 | 1.2 | 1.3 | 1.3 | 1.2 | 1.4 | 1.9 | 1.0 | 1.0 |
| 24/192 2.0, very high | 5 | 1.6 | 1.6 | 1.1 | 1.6 | 1.5 | 1.5 | 2.6 | 2.3 | 1.0 | 1.0 |

**Hybrid WavPack encoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 16/44.1 2.0, fast | 5 | 2.1 | 2.2 | 1.8 | 1.6 | 1.7 | 1.9 | 2.2 | 2.2 | 1.2 | 1.3 |
| 16/44.1 2.0, normal | 5 | 2.3 | 2.3 | 1.9 | 1.8 | 1.8 | 2.1 | 2.3 | 2.4 | 1.0 | 1.2 |
| 16/44.1 2.0, high | 5 | 2.6 | 2.8 | 2.2 | 1.9 | 1.9 | 2.1 | 2.2 | 2.3 | 0.9 | 0.9 |
| 16/44.1 2.0, very high | 5 | 2.8 | 2.9 | 2.3 | 1.9 | 1.9 | 2.2 | 2.2 | 2.3 | 0.8 | 0.9 |
| 24/96 2.0, fast | 5 | 1.8 | 1.9 | 1.6 | 1.5 | 1.6 | 1.7 | 1.7 | 1.8 | 1.1 | 1.1 |
| 24/96 2.0, normal | 5 | 2.0 | 2.0 | 1.7 | 1.7 | 1.8 | 1.9 | 1.9 | 2.0 | 0.9 | 1.0 |
| 24/96 2.0, high | 5 | 2.4 | 2.6 | 2.0 | 1.8 | 1.9 | 2.1 | 1.9 | 2.1 | 0.8 | 0.8 |
| 24/96 2.0, very high | 5 | 2.6 | 2.8 | 2.2 | 1.9 | 1.9 | 2.1 | 2.0 | 2.2 | 0.7 | 0.8 |
| 16/44.1 2.0, .wv and .wvc, fast | 5 | 2.2 | 2.3 | 1.8 | 1.6 | 1.7 | 1.8 | 1.9 | 1.9 | 1.5 | 1.3 |
| 16/44.1 2.0, .wv and .wvc, normal | 5 | 2.4 | 2.3 | 1.9 | 1.8 | 1.8 | 1.9 | 2.0 | 2.1 | 1.3 | 1.2 |
| 16/44.1 2.0, .wv and .wvc, high | 5 | 2.7 | 2.8 | 2.2 | 1.9 | 1.9 | 2.0 | 2.0 | 2.1 | 1.1 | 1.0 |
| 16/44.1 2.0, .wv and .wvc, very high | 5 | 2.8 | 2.9 | 2.3 | 2.0 | 1.9 | 2.1 | 2.0 | 2.2 | 1.0 | 0.9 |
| 24/96 2.0, .wv and .wvc, fast | 5 | 1.9 | 2.0 | 1.6 | 1.6 | 1.6 | 1.7 | 1.5 | 1.7 | 1.1 | 1.0 |
| 24/96 2.0, .wv and .wvc, normal | 5 | 2.1 | 2.1 | 1.7 | 1.7 | 1.8 | 1.9 | 1.8 | 1.9 | 1.0 | 1.0 |
| 24/96 2.0, .wv and .wvc, high | 5 | 2.4 | 2.5 | 2.0 | 1.9 | 1.9 | 2.0 | 1.8 | 2.0 | 0.8 | 0.8 |
| 24/96 2.0, .wv and .wvc, very high | 5 | 2.6 | 2.7 | 2.2 | 1.9 | 1.9 | 2.0 | 1.9 | 2.1 | 0.7 | 0.8 |

**DSD in WavPack, encoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| DSD64 2.0, high | 5 | 2.1 | 2.1 | 1.9 | 1.4 | 1.5 | 1.7 | 1.2 | 1.6 | 0.9 | 0.9 |
| DSD64 2.0, fast | 5 | 1.6 | 1.7 | 1.7 | 1.5 | 1.4 | 1.3 | 1.3 | 1.4 | 0.8 | 0.8 |
| DSD64 5.1, high | 5 | 1.9 | 1.9 | 1.6 | 1.4 | 1.4 | 1.5 | 1.2 | 1.5 | 0.9 | 1.0 |
| DSD64 5.1, fast | 5 | 1.5 | 1.7 | 1.5 | 1.4 | 1.4 | 1.3 | 1.3 | 1.4 | 0.9 | 0.8 |

**Hybrid WavPack with its .wvc, decoding**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 16/44.1 2.0, fast | 5 | 1.8 | 1.9 | 1.6 | 1.6 | 1.6 | 1.6 | 1.7 | 1.8 | 1.6 | 1.9 |
| 16/44.1 2.0, normal | 5 | 1.8 | 1.8 | 1.5 | 1.5 | 1.5 | 1.5 | 1.7 | 1.7 | 1.6 | 1.9 |
| 16/44.1 2.0, high | 5 | 1.7 | 1.7 | 1.5 | 1.4 | 1.4 | 1.5 | 1.7 | 1.7 | 1.6 | 1.9 |
| 16/44.1 2.0, very high | 5 | 1.7 | 1.7 | 1.5 | 1.3 | 1.4 | 1.4 | 1.7 | 1.6 | 1.7 | 2.0 |
| 24/96 2.0, fast | 5 | 1.8 | 1.9 | 1.6 | 1.5 | 1.5 | 1.6 | 1.7 | 1.7 | 1.6 | 1.9 |
| 24/96 2.0, normal | 5 | 1.7 | 1.8 | 1.5 | 1.5 | 1.5 | 1.5 | 1.7 | 1.7 | 1.6 | 1.9 |
| 24/96 2.0, high | 5 | 1.7 | 1.7 | 1.5 | 1.3 | 1.4 | 1.5 | 1.7 | 1.6 | 1.6 | 1.9 |
| 24/96 2.0, very high | 5 | 1.6 | 1.7 | 1.4 | 1.3 | 1.3 | 1.4 | 1.7 | 1.6 | 1.7 | 2.0 |

**Dolby Atmos, decoding and rendering**

| | Clips | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 7.1.4 | 5 | 3.3 | 3.0 | 2.8 | 1.9 | 2.0 | 2.5 | 2.3 | 2.4 | 3.5 | 3.0 |
| headphones | 5 | 4.3 | 4.3 | 3.8 | 3.3 | 3.2 | 3.9 | 5.0 | 4.9 | 9.6 | 10.4 |

## Playback threads ([src/ahead.rs](src/ahead.rs), [src/spread.rs](src/spread.rs))

- The engine reads from `Ahead`: a thread that decodes up to 3 s ahead of the output. Once it is at the end the next track is opened (`prepare_next`), as
  that can take longer than the device's buffer lasts.
  `next` and `seek` wait for it, a seek only until something else is asked for: the last one counts. A seek must work after the end was decoded, as that is still to be heard.
- While a track is being opened, or its decoder is waiting, the engine looks at its commands every 20 ms (`Engine::opened`, `Ahead::within`): Next, Play and Stop don't wait for a share. What was meant for that
  track, as a seek, is done once it is open.
- What a decoder gives in crumbs, as TrueHD's units, is joined to pieces of 50 ms (`store` in ahead.rs).
- The engine's tests play into a stand-in for the device (`tests::DeviceOut` in engine.rs), which records what is heard.
- Heavy work is shared out over up to four threads by `spread`, only where `Decoder::spread` or `DsfStream::spread` was called: by the engine and
  the media server. The converter lends spare threads to DST tracks only (`spread::lend`, `DstFrames::share`), also where AVX2 does eight frames at once. What comes out must be the same with any number: `threads_change_nothing`, `dsd_threads_change_nothing`.
- The setting `threaded` (Settings > DSD, the app's Player settings, `BARFOO_THREADED=off`) keeps that work on one thread: `spread::threads` is then 1.
  On is the default. The thread that decodes ahead stays.
- Settings > Resampling selects an optional local PCM target (`resample_rate`), whether lower rates pass through
  (`resample_keep_lower`, on by default) and SoX precision for local PCM and DSD (`resample_precision`).
  The converter remembers its own SoX precision in `convert.precision` and uses it for PCM and DSD.
  Check for DTS in PCM before resampling. Keep raw DTS and IEC 61937 passthrough intact.
- DSD is resampled once, from the DSD filter's rate (an eighth of DSD's) to that of the output: 176.4 kHz, the setting `dsd_rate` (Settings > DSD; only
  `Stream::open`, so not DLNA or phones), or what the converter was asked for (`Decoder::open_dsd_at`, with 32 bits).
- DSD to PCM ([src/dsdpcm.rs](src/dsdpcm.rs)) has a native filter for each channel and one resampler, whose channels (`Stream::lanes`) the threads share out. With more channels
  than threads the stretch is cut into parts, so that no thread is idle.
- That filter ([src/dsdpcm/filter.rs](src/dsdpcm/filter.rs)) must give FFmpeg's floats, bit for bit. The portable code adds in FFmpeg's order, eight samples at
  once. AVX2 adds whole numbers in another order, in assembly, and makes again by the portable code what might round differently, 0.3% of the samples of real
  music. `sums_are_as_near_as_said` proves its bound for all bytes: change the tables' constants only with it. Silence is always made again.
- No gain there, don't add: gathers, FFmpeg's order in AVX2, 64-bit sums, four stretches of a packet by turns, whole-number sums in portable code.
- Where DSD is unpacked first, the next stretch is while the one before is converted (`convert_dsd`), as neither can use all threads all the time.
- DST frames and WavPack's DSD blocks are unpacked on several threads too; DST not where AVX2 does eight frames at once. After a seek WavPack
  begins with one thread's worth, so that sound comes soon.
- Everything else is decoded on the one thread.
- The helpers of `spread` stay for ten seconds and wait for more work, as starting a thread takes a tenth of a millisecond. A panic in one comes out of `spread`.
- The next track's tags are read with its opening (`Ahead::tags`), only when ReplayGain applies: never read files on the playback thread.
- ReplayGain turns floats down where they are made (`Stream::open_with`, `Ahead::turned`), before they become whole numbers: lossy sound may go above full scale, and would else be clipped although it is turned down.
- A resampler begins `LEAD` (0.05 s) before a range, at a time that is a whole frame in both rates. So tracks of one file join, in playback and in the converter. Separate files still have a resampler each.
- What comes before that place is passed over by its time (`not_for_resampler`). DVD-Audio's PCM packets have none, so theirs is counted on.
- A stream may change its rate or channels: [src/fit.rs](src/fit.rs) brings what follows to the track's format.
- ALSA: PCM with a number of channels that the device refuses is padded with silent ones (`speakers::padded`). Without hardware pause the frames that a pause throws away are written again (`Written`). Neither has been
  tried on a real device.
- Time the build without the window: GTK's libraries keep a thread busy for the first seconds.
- No gain, don't add: giving decoded blocks' memory back to the decoders.

## Files ([src/decode.rs](src/decode.rs))

- Bare FLAC, WavPack, DSD and plain PCM files have readers of their own. All else is taken apart by `demux::open`, and `open_demuxed` picks the decoder by the stream's codec.
- Time 0 is the first sample heard. Starts, ends and seeks are exact to the sample, for lossy files too: `avcodec::Decoder` trims by the packets' times.
- Lossless packets go through [src/decode/packets.rs](src/decode/packets.rs), which counts samples: a packet's own time only counts at the beginning, after a seek or damage, and where it shows a hole.
- [src/decode/av.rs](src/decode/av.rs) places libavcodec's frames in time. After a seek a frame may lie wholly before the place sought: `Audio` is empty then.
- DTS in PCM is decoded from `DTS_PREROLL` before the place sought, as its bands may be predicted from what came long before.
- Frames of another rate or layout than the first are brought to the track's format by [src/fit.rs](src/fit.rs).

## Converter ([src/convert.rs](src/convert.rs))

- Samples that change go through 64-bit float once and are quantised with TPDF dither below 32 bits ([src/convert/quantiser.rs](src/convert/quantiser.rs)). Its output must not change: `as_one_by_one` has the
  definition.
- Time it only in builds with the usual LTO: in others the mixer is more than ten times slower.
- An existing output is looked for again just before the new file takes its place, and that one is on the disk first. Part files have the process id in their names.
- Pictures in a track's file go along (`pictures_of`), but not from disc images, nor to phones. WavPack holds one of each kind, FLAC none above 16 MB.
- `titlefmt::sanitize` puts `_` before names that are devices on Windows.

## Library ([src/scan.rs](src/scan.rs), [src/sort.rs](src/sort.rs), [src/m3u.rs](src/m3u.rs), [src/fpl.rs](src/fpl.rs))

- A file that can't be read when adding is named in the problem log, except cue sheets and macOS's `._` files (`stray`).
- Folders are listed on several threads, but come out in the order of their names. Searches go through `track::Query`, made once for all tracks.
- A line of a playlist that begins with `#` is a file only where that is there.
- foobar2000's `.fpl` is undocumented: fpl.rs says what is known. It names tracks by a number in their file, which `fpl::choose` turns into barfoo's `subtrack`. An SACD's count the stereo area first, then the multichannel one, also where only
  one area is in the playlist. For other discs the numbers aren't known: length and format decide, and what stays unclear is left out and reported. Chapters and cue sheets inside a file aren't read: the file is added whole.
- `scan::wanted` gives files with the tracks picked in them, `scan::expand` only the files.
- `BARFOO_FPL=<file> cargo test real_playlist -- --ignored --nocapture` compares a real one with what is added.

## FLAC ([src/flac](src/flac/mod.rs))

| Part | Rust, all processors | x86-64 | ARM |
|---|---|---|---|
| MD5 | Hashing put off, so that it can go with other work (`md5::Deferred`) | Assembly | Assembly |
| MD5 together with | | Autocorrelation, fixed predictors' estimate and residual, partition sums | Autocorrelation on large cores, up to 9 lags |
| `barfoo verify` | Eight files open at once | Hashed together, AVX2 or AVX-512VL | One by one |
| Autocorrelation and predictors | Pairs of channels | Left, right, mid and side together, AVX2; on Intel's processors with FMA for most numbers of lags | Two and two, NEON |
| Residuals and partition sums | Input's range checked in one pass | AVX2, sums made with 16-bit residuals; AVX-512 VNNI for 24-bit | NEON |
| Fixed predictors' estimate | | AVX2, AVX-512 | NEON |
| Rice writer | Appends in groups | Assembly, two or four symbols at a time | Assembly, the next group prepared meanwhile |
| Rice reader | One bounds test a group | Compiled for AVX2, BMI and MOVBE; on Intel's processors the codes of two frames by turns, in assembly ([two.rs](src/flac/bitreader/two.rs)) | Assembly on small cores ([rice64.rs](src/flac/rice64.rs)), portable on large |
| 24-bit residuals | In `f64` | See above | SVE where there is some, up to order 12 ([sve.rs](src/flac/encoder/sve.rs)); samples put side by side once for all predictors |
| Channels side by side | Plain loops | AVX2, eight rows at once with 3 to 8 channels, decoding and encoding | NEON, two channels |
| Undoing predictions | Plain loops | AVX2, two or four channels at once; AVX-512 for high orders in 24-bit; on Intel's processors `vpmaddwd` for 16-bit and `f64` with FMA, in assembly, for 24-bit from order 7 on | NEON, two channels |
| CRC-16 | Tables | Carry-less multiplication | PMULL |
| Samples as the MD5's bytes ([pack.rs](src/flac/pack.rs)) | A loop for each number of bytes | AVX2 | Plain loops |

- A port of libFLAC 1.5. Never use FFmpeg's FLAC codec, libFLAC, `flac` or `metaflac`.
- Seeks are exact to the sample. The first block's format counts, not the stream info's. A stream cut from a longer one keeps
  its frame numbers, so positions count from the first frame (`Flac::first`).
- `barfoo verify <files>` checks FLAC, WavPack and TAK against their MD5s. WavPack files that are damaged or cut count as failed, also where the MD5 can't be found for that reason.
- On Intel's processors `find_next` looks for the next frame's header in what is buffered, and `read_two` reads both frames' codes by turns, as counting zeros takes three cycles there. If the first
  frame doesn't end where the second was found, what was read of that is dropped. Frames of fewer than 512 samples are read one by one, and blocks of fewer than 64 keep the general prediction loops.
- `find_next` looks no further than an uncompressed frame reaches, and at 64 places at most: without that a file full of headers takes minutes.
- The products in `double_loop` and the fused autocorrelation are exact in `f64`, so the results are the same bits. FMA doesn't pay for five and seven lags.
- The decoder reads 128 KiB at a time, and 1 MiB after eight reads in a row; a seek makes it small again.
- A seek that fails with the file's seek table is tried again without it. A change of the sample rate, or to more bits, within a stream is an error.
- In Ogg, Matroska and MP4 the numbers in FLAC's frames count, not the container's times (`Flac::demuxed`). Missing frames are noted by the decoder.
- An album in one Matroska file may be several streams joined, each numbered from 0: `Times::follow` lets them go on from each other, and after a seek takes the place from the container, whose times may be rounded to a
  millisecond.
- `rustc --test` on a copy of `src/flac` whose `target_arch = "x86_64"` is replaced by another name checks the code for all other processors on a PC.
- Time the encoder with `Encoder::new_seekable`: `Encoder::new` makes no MD5.
- No gain, don't add: AVX-512 MD5 for one stream, hand-written assembly for the LPC restore loop (but for Intel's processors: `double_loop`), VNNI for 16-bit residuals, loading
  a group ahead in ARM's Rice reader in Rust, MD5 woven into ARM's four-channel autocorrelation.

## WavPack ([src/wavpack](src/wavpack/mod.rs))

| Part | Rust, all processors | x86-64 | ARM |
|---|---|---|---|
| Predictors | All in one loop, each a frame behind the one before ([wave.rs](src/wavpack/wave.rs)) | Assembly main loop, AVX2; on Intel's processors with `vpmaddwd` | NEON with `rdm`, or assembly, one predictor after the other ([small.rs](src/wavpack/arm/small.rs), encoding [ahead.rs](src/wavpack/arm/ahead.rs)): `all_in_one` chooses by core and mode |
| Entropy reader | Table of codes | Assembly, another for Intel's processors (`lean_word`) | Assembly |
| Entropy writer, stereo | Table of codes | Assembly, AVX2 and AVX-512 | Assembly |
| MD5 | FLAC's | Woven into the encoder's prediction loop | FLAC's assembly |
| Last steps of decoding: joint stereo, checksum, low bits, floats, shift, places | One pass over each batch ([finish.rs](src/wavpack/finish.rs), [float.rs](src/wavpack/float.rs)) | AVX2 ([samples.rs](src/wavpack/x86/samples.rs)) | Portable |
| Before encoding: low bits split off, channels taken apart, starting medians, a preset's cost, bytes for the MD5 | Plain loops | AVX2 ([samples.rs](src/wavpack/x86/samples.rs)) | Portable |
| Checksums and memory | Eight values at a time; blocks' memory kept | Same | Same |
| Extra mode | Likeliest presets trained eight at once | AVX2 | NEON on large cores |
| Hybrid, reading words | State in registers, code for each channel, no branch on a bit | Assembly: one refill a frame, classes from vectors | Assembly, the vectors' work spread over the next sample |
| Hybrid, encoding | All predictors' work for a frame at once (`Bank` in [hybrid.rs](src/wavpack/hybrid.rs)) | Whole frames in assembly, AVX2 (`frames_with`); mono in intrinsics | The same, NEON |
| Hybrid, noise shaping | One division a frame, exact only near a rounding edge ([shaping.rs](src/wavpack/shaping.rs)) | Compiled for AVX2; taken off in vectors | Portable |
| DSD fast, decoding | Pooled memory | Eight blocks, a lane each | Two blocks by turns, assembly |
| DSD fast, encoding | One multiplication for a table's start and share | Two blocks by turns, assembly | The same, but not on the A76 |
| DSD high, decoding | Portable vector loop | Eight blocks, assembly, AVX2 or AVX-512 | Eight blocks, assembly |
| DSD high, encoding | Fast form only made when it could win | Both channels' filters beside the coder, assembly | The same |

- A port of WavPack 5.9.0. Files are those of `wavpack --no-threads` byte for byte; DSD's are those of `-m` for a DFF, but for the total
  length, which only the first block has. Floating point is decoded, not encoded.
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
- Damaged blocks play as silence, so what follows keeps its time. Where the last block is damaged, silence goes on to the length that the file states. A file that was cut ends where it was cut.
- `Blocks` in [mod.rs](src/wavpack/mod.rs) reads a block together with the next one's header, into memory that is kept.
- Bytes after the last frame that are no block (tags without a header, zeros) aren't damage when all frames came.
- `stored_md5` gives an error for damaged and cut files, which `barfoo verify` counts as failed. A file whose settings speak of an MD5 that it lacks, with all its audio there, is skipped.
- The joint stereo flag means nothing in a block with one coded channel.
- When the converter replaces a .wv by one without a .wvc, the old .wvc is deleted only after the new file is in place.
- A DSD track is listed as 8-bit at 352,800 Hz or more (`Track::is_dsd_wavpack`). The converter keeps DSD as DSD when the target is
  WavPack and bits, rate, channels and gain are left as they are ([src/dsdsrc.rs](src/dsdsrc.rs)); qualities above Normal take the high mode.
- Tests: `vectors_do_as_the_loops_do`, `same_words`, `reference_presets`, `reference_hybrid`, `damaged_corrections`, `hybrid_files_with_exact_samples_come_back`, `vectors_encode_as_pairs_do`, `nothing_lost_is_as_lossless`,
  `usual_files_as_all_others`, `weights_as_the_exact_ones`, `reference_dsd`, `dsd_together_as_one_by_one`,
  `dsd_encoders_agree`, `last_steps_as_the_plain_ones`, `samples_encoded_as_by_the_plain_code`, `files_as_from_the_plain_code`, `a_damaged_end_is_silence`, `bytes_after_the_audio`, `damaged_files_fail_verification`. Run ARM's on a large and a small core.
- 32-bit ARM decodes eight blocks of the high mode at once, in assembly. Its filters stay in memory and shifting bytes out is a function of its own, as
  there are only sixteen vector registers.
- The order of ARM's DSD instructions comes from a search by a program: changing a line by hand easily costs 10%.
- No gain, don't add: AVX-512 for `wave::fan` or the PCM decoder, MD5 woven in on ARM; for hybrid files a fixed number of halvings, vectors for noise moved
  up when decoding (it is nearly always moved down); for DSD gathers, sixteen lanes, eight lanes
  for ARM's fast mode, vectors for one channel.
- No gain on Intel's processors, don't add: in the AVX2 loop of DSD's high mode gathers by broadcasts, shifts by shuffles or the other channel's filter woven
  in (2% at most, as two chains of about 30 cycles bound it); in the entropy writer one shift instead of two or masks for its blends; `vpmaddwd` for
  the hybrid encoder's predictors (1 to 3%); vectors for the checksum of DSD bytes in the encoder's fast mode.
- Not tried on a real SACD or renderer.

## DST ([src/dst.rs](src/dst.rs))

| Part | Rust, all processors | x86-64 | ARM |
|---|---|---|---|
| Bit loop | Newest 16 bits from tables, the rest summed ahead from `Rows` | Assembly, AVX2: adds a row every fourth bit | Assembly, 32-bit multiplications; orders of their own from 3 channels on for the A55 ([small.rs](src/dst/arm/small.rs)) and the A510, A715 and X3 ([a510.rs](src/dst/arm/small/a510.rs)) |
| Several frames | One by one | Four in one AVX2 vector, eight in two or one AVX-512 vector (two halves for mono) ([many.rs](src/dst/many.rs)) | Single frames by default, four with `BARFOO_DST=neon4` ([neon.rs](src/dst/neon.rs)) |

- A change of filter replays the last 128 bits from the output, leaving the newest four for the bit loop. No separate sample history.
- Portable Rust expands the probability tables for mono and stereo. From three channels up it uses a shorter loop
  when every filter in the frame has at most 32 taps.
- Both ARM assembly loops skip the unused sums for frames with at most 32 taps throughout. They use fixed probabilities
  when each channel has a constant table for the current stretch, except on 64-bit cores with orders of their own (not the A76) with longer
  filters from three channels up, where those are faster. ARM64 also expands varying stereo probabilities.
- Four-frame NEON is experimental. It needs four coded frames with valid headers per batch. With fewer it reuses the
  parsed headers for single-frame decoding. Enabling it replaces the usual ARM playback thread splitting.
- On x86-64 the bit loop rounds filter lengths up to 16, 64 or 128 taps and skips the rest. Batches also have 32- and 96-tap paths.
  Mono batches update all 128 taps and keep that length across probability changes.
- On x86-64, three or four coded frames use four lanes. With three frames and more than two channels, use them only for filters up to 32 taps
  throughout. Five through eight frames use eight lanes, with the same short-filter restriction for five on AVX2 with four or more channels.
- In x86-64 batches, `add_rows` advances the predictions in place. Each vector reads eight sums ahead of where it writes.
- For one frame of mono or stereo, x86-64 assembly keeps constant probabilities in registers and indexes varying ones directly by
  prediction magnitude. The sum of absolute filter coefficients bounds how far to repeat the last probability.
- In x86-64 batches, each channel skips lookups when all its lanes have constant tables. The other lookups read two 32-bit entries
  at once and the multiplication uses only the first.
- Ported from libdstdec. `DstFrames` is what playback, the converter and the DSF stream use.
- `cargo test dst::` compares all versions with fixed checksums. `barfoo dstbench <sacd.iso> [frames] [stereo|multi]` times real frames;
  its MD5 must not change.
- No gain, don't add: AVX-512 VNNI for one frame, two frames interleaved in scalar assembly, prefetching `Rows`, reading the headers several bits at a time.

## MLP and TrueHD ([src/mlp](src/mlp/mod.rs))

| Part | Rust, all processors | x86-64 (AVX2) | ARM |
|---|---|---|---|
| Residuals | From a register, refilled rarely | Assembly, a row read while an earlier one is predicted; AVX-512's registers; a loop of its own for Intel's processors without AVX-512 ([intel.rs](src/mlp/x86/intel.rs)) | Assembly: the same on large cores; small ones read a block first |
| Predictors | Two channels in one loop, a version for each pair of orders | All channels in a vector, in that loop | Large cores in that loop, small ones two channels at a time |
| Matrices | Zeros skipped, coefficients read without a branch | Assembly up to 9 terms, intrinsics for 10; the stream's bits only where a matrix takes some | Assembly |
| Noise | 64 bits at a time, only when used | Rust | Second kind in assembly |
| Checksum and output | Sixteen bytes a step | One pass with shift and range check | One pass |

- A port of the crate `truehd` 0.9.0 (Apache 2.0). FFmpeg's decoder is LGPL: run it as a check, never copy it.
- The largest set of up to 7.1 is decoded. The fourth substream is Atmos's (below).
- A unit that can't be decoded is silence for its length, up to the next restart point, and is logged.
- A stream that changes its channels in the middle, as on discs with stereo tracks after those in 5.1, goes on in the first ones: channels go
  where they belong, unchanged, and the others are silent. Another rate is converted to the first ([src/fit.rs](src/fit.rs)).
- Units that are missing are found by the output times in the restart headers (`Decoder::missing`), and are silence and damage. Where major syncs
  come regularly a time that doesn't fit their distance is that of another stream joined on, and nothing is missing.
- A DVD-Audio track has the format of the first major sync within it, not that of the units before it that are decoded for it.
- `x86.rs` keeps a plan for each substream and brings only those channels up to date that `Channel::news` marks: whatever changes a channel's numbers must set it.
- `Fast` begins at a whole page on x86-64: otherwise it is by luck which loads look like stores on their way, which costs up to 5%.
- `Decoder::segment` must write every row of the unit or give an error: `decode` doesn't clear its output first.
- The tests compare with the `ffmpeg` program and leave that out where there is none.
- A unit that comes again where streams were joined isn't heard twice (`End::again`).
- In files the demuxer's times are right to the sample, also after a seek, which leads to a major sync. What lies before 0 or after an exact end isn't heard (`mlpsrc::trim`, for DTS too).
- `Fast::columns` must begin at a whole cache line. Constants for the checksum must be `const`.
- On the A55 changing a line of assembly easily costs a lot: count cycles again.
- Tests: `random_streams_as_ffmpeg`, `random_truehd_as_ffmpeg`, `assembly_as_the_plain_loops`, `encoded_music_comes_back`.
- No gain, don't add: two substreams read in one loop, matrices over whole rows on ARM, larger tables on x86-64; on Intel's processors matrices in `f64` with FMA, Atmos's neither.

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
- Real Atmos streams are only timed. Not tried: speakers with heights, listening.

## DTS-HD Master Audio ([src/dts](src/dts/mod.rs))

| Part | Rust, all processors | x86-64 | ARM |
|---|---|---|---|
| Core's synthesis and LFE | Eight samples of a band at once, products in `f64`, which are exact (`Eight` in [fast.rs](src/dts/fast.rs)). No clipping in the transform where the bands' sizes add up to 2^22 at most (x86-64) | Intrinsics, AVX2 and AVX-512; the window makes two outputs from each load, and its history moves back only every fourth time | The same in NEON, in whole numbers |
| Core's samples | Codes read several at a time, digits from tables, whole rows scaled at once, two bands predicted together. Without Huffman codes, as in all discs looked at, a band's samples of all parts in one go | AVX2, all of a channel's bands read and scaled at once with one branch a band ([samples.rs](src/dts/samples.rs)) | Scaled in NEON |
| Rice codes | Two to eight at a time, their length checked once a group | Assembly, two segments by turns when they have 128 samples or more ([x86.rs](src/dts/x86.rs)) | Portable |
| Predictors | A loop for each order | Intrinsics, up to eight channels of all sets at once: with AVX2 in `f64`, several sums side by side (`mixed` in [xll.rs](src/dts/xll.rs)); with AVX-512, and on AMD's processors for short orders, sums that move on, a loop for each two orders | NEON, unrolled for each two orders with 7 or 8 channels |
| Joining two bands | One step after another | AVX2 and FMA, in `f64`: one instruction multiplies, subtracts and rounds, seven vectors side by side ([join.rs](src/dts/join.rs)). Input of more than 26 bits takes the plain steps | All steps at once for eight samples, NEON |
| Output | Eight by eight, turned round | AVX2, four samples of 3 to 8 channels at a time | NEON |

- A port of the crates `karbon-audio` and `karbon-audio-lgpl` 0.3.6, after FFmpeg's decoder; FFmpeg's source may be followed here.
- Only for streams with a lossless part (`Params::dts`); any other kind goes to libavcodec. DTS:X objects aren't decoded.
- A band has as few as 16 samples in a frame of the core, so a wrongly foreseen branch for each band costs as much as reading it.
- A long sum in one register holds up the predictors: each product waits for the one before. They are split into sums of about five products.
- The core is decoded in fixed point, as the lossless part is the difference to it. Seeks begin earlier: in files by `demux::preroll`, on Blu-rays by `PREROLL`, as far as clips have one clock.
- Some discs have the core and its extension in PES packets of their own: [units.rs](src/bluray/units.rs) joins them.
- A packet that isn't supported once something was decoded is damage, as the core's header has no check. Before a packet has described the channels nothing is decoded.
- Packets that can't be decoded for a second are silence of their length.
- The last entries of `MOD64_A` and `MOD64_C` in tables.rs follow FFmpeg, not the crate.
- What can't be decoded right after a seek isn't heard, but its length counts: else a chapter begins a packet late.
- DTS in 16-bit PCM (`DtsPcm` in decode.rs) keeps the PCM's time, with silence before its first frame. It counts as DTS only when a second frame follows after exactly the time that the first one lasts, as music can hold the sync word.
- Tests: `bands_joined_as_step_by_step`, `bands_as_step_by_step`, `synthesis_as_the_plain_one`, `nothing_to_clip_where_nothing_is_loud`, `channels_in_order_as_one_by_one`, `two_rows_as_one_by_one`, `predictors_as_the_plain_ones`, `all_versions_agree`, `random_cores_as_ffmpeg`,
  `random_lossless_as_ffmpeg` (`BARFOO_DTS_ROUND` runs one round), `files_as_ffmpeg` (ignored; `BARFOO_DTS_FILES`, separated as `PATH` is). FFmpeg can't check more than two XXCH channels, or an LFE in core frames of 256 samples.
- Speed is measured on the decoder alone, on packets in memory.
- Predictors in vectors only look for clipping, and make a block again where there was some.
- Vectors must not be made in closures or `array::from_fn`: AVX2 was less than half as fast with them. Rice codes neither:
  a closure isn't compiled for BMI2.
- No gain, don't add: additions by FMA in the synthesis on Intel's processors; the synthesis' history in 32 bits; on 64-bit ARM FLAC's assembly for Rice codes; on ARM two segments' Rice codes by turns (assembly, three ways), a Rice loop for
  each parameter, `f64` for the synthesis. The window's loop there already keeps the multiplier busy.

## Packet decoders ([src/demux/decoder.rs](src/demux/decoder.rs))

- ALAC, TTA, Monkey's Audio, TAK and WMA Lossless have one shape, `PacketDecoder`. Give `decode_many` as many packets as `at_once` says: ALAC, TTA and Monkey's Audio are then up to several times as fast.
- Damaged packets are errors and leave the output as it was. All have a portable version and one for AVX2, none for ARM or AVX-512, and a `made.rs` that makes streams for the tests and `barfoo bench`.
- **ALAC** ([src/alac.rs](src/alac.rs)): after Apple's decoder; FFmpeg's source isn't followed here. With AVX2 the codes of four packets are read at once in lanes of 64 bits (`four` in
  [x86.rs](src/alac/x86.rs)). Long codes and rows of zeros are read one by one, and where there are many the rest of each packet by itself. Test: `four_go_together`.
- **TTA** ([src/tta.rs](src/tta.rs)): from the format's description, up to 24 bits; 32 are refused.
- **Monkey's Audio** ([src/ape.rs](src/ape.rs)): after FFmpeg's apedec.c and ape.c, whose source may be followed here; never Monkey's Audio's own. Versions 3.80 to 3.99x.
  - Eight frames at once ([lanes.rs](src/ape/lanes.rs)) from version 3.99 on. One alone has code of its own ([one.rs](src/ape/one.rs)), where `alone` keeps the compiler from putting single numbers into vectors, which costs a lot.
  - Files of more than two channels and versions beyond 3.99 are only taken when the first frame's checksum is right. Some 24-bit files need the last predictor in 64 bits: only the checksum tells (`wide`).
  - What the lanes got wrong is done again one by one, so a fault there only costs time and no other test shows it: `eight_really_go_together` does.
  - No gain, don't add: both channels' filters by turns in lanes; Newton's method in place of the lanes' divisions. Not tried: lanes for versions before 3.99.
- **TAK** ([src/tak.rs](src/tak.rs)): after FFmpeg's takdec.c. Up to six channels. A frame whose format isn't the file's is silence.
- **WMA Lossless** ([src/wmal.rs](src/wmal.rs)): after FFmpeg's wmalosslessdec.c, but as Windows' decoder where the two differ. Frames run across packets: a packet's sound comes when the next one is there (`behind`, `finish`). After
  `reset` sound begins at the first frame that sets all filters anew, so `Packets::seek` goes back until that is early enough. It has no checksum: damage isn't always noticed.

## Resampler ([src/soxr.rs](src/soxr.rs), [src/soxr](src/soxr))

| Part | Rust, all processors | x86-64 |
|---|---|---|
| Which filters a change takes ([design.rs](src/soxr/design.rs), [plan.rs](src/soxr/plan.rs)) | As libsoxr, shared by all streams with the same rates and precision | Same |
| Stages ([stages.rs](src/soxr/stages.rs)) | Vectors of four as arrays ([simd.rs](src/soxr/simd.rs)) | AVX2 and FMA, the loops that matter in assembly ([x86.rs](src/soxr/x86.rs)) |
| Transforms ([fft.rs](src/soxr/fft.rs)) | barfoo's own | Assembly |
| Rounding, gain, dither ([quantise.rs](src/quantise.rs)) | Plain loops | Compiled for AVX2, the dither's random bytes in assembly |

- A port of libsoxr 0.1.3's constant-rate engine for linear phase. Up to 20 bits of precision it works in `f32`, above that in `f64`. Vectors and plain code may differ by rounding.
- Samples of any kind go in and come out as they are: `Stream::convert`. Packets of any size give the same samples.
- A rate can become 1024 times higher at most (`MOST_UP`): a file that says 1 Hz would take gigabytes.
- Tests: `as_libsoxr` (with libsoxr on the PC, or named by `BARFOO_SOXR_LIBRARY`), `vectors_as_the_plain_code`, `packets_change_nothing`, `channels_together_as_one_by_one`, `sines_stay_and_go`.
- No gain, don't add: assembly for `merge4`, longer blocks in `f64`, prefetching the interpolated polyphase filter's table, a matrix for small levels, numbers of coefficients known when compiled in `halve`.

## ReplayGain ([src/rg.rs](src/rg.rs))

- The filters run four channels in a vector (AVX2 and FMA). Vectors and the plain loop differ by rounding only: `all_ways_agree`.
- Filter states below 1e-200 become 0: silence would otherwise fade into denormal numbers, which are slow.

## Demuxers ([src/demux](src/demux/mod.rs))

- `demux::open` looks at what a file holds, not at its name. An encoder's priming lies before time 0; `Length::Exact` and `Packet::end` are the first sample not heard. Whoever decodes drops what is outside.
- `Packet::frames` isn't always in ticks of the stream's clock: to find a place compare the packets' times. `preroll` says how far before it a decoder has to begin.
- Tags are under FFmpeg's names ([names.rs](src/demux/names.rs)). Several values of a field are joined with "; ".
- FFmpeg is only run as a check, as a program; its demuxers are never copied, but for TAK's and Monkey's Audio's ([tak.rs](src/demux/tak.rs), [ape.rs](src/demux/ape.rs), LGPL). `BARFOO_REAL=<list of files> cargo test real_files -- --ignored --nocapture` compares real files with
  its packets.
- A disk or server that can't be read is an error, never the end of a track: `failures_are_no_ends`.
- **Bare streams** ([bare.rs](src/demux/bare.rs), [mp3.rs](src/demux/mp3.rs), [aac.rs](src/demux/aac.rs), [dtshd.rs](src/demux/dtshd.rs)) have no table to seek by: a seek reads on from the last known place. Lengths that no header
  gives are estimated (`Run::measure`): never judge damage by them.
- **MP4 and QuickTime** ([mp4](src/demux/mp4/mod.rs)): the edit list says where the sound begins and ends; for AAC where it has no priming, iTunSMPB does. In a lossless file that tag is a leftover and doesn't count.
  - Several edits are played one after the other, in fragmented files only the first with sound. As in FFmpeg a packet that begins before its edit isn't heard: silence of its length.
  - Rate, channels and speakers of AC-3, E-AC-3, TrueHD, DTS and HE-AAC come from the first packets ([first.rs](src/demux/mp4/first.rs)): the file's own fields are wrong for most of them.
  - Not read: encrypted sound, sound in other files, `mdat` without `moov`, `ctts`, chapters.
- **Matroska** ([mkv.rs](src/demux/mkv.rs)): times are rounded, so samples are counted, and a block's time only tells whether the count still holds. Some files have fine ticks but times rounded to milliseconds: `look` finds that out.
- [samples.rs](src/demux/samples.rs) tells how many samples a packet holds without decoding it. A codec that is to come out of Matroska or Ogg to the sample needs an entry there.
- **Ogg** ([ogg.rs](src/demux/ogg.rs)): chained files are one track while codec, rate and channels stay the same, but FLAC's, which end with the first.
- **WAV, W64, AIFF** ([riff.rs](src/demux/riff.rs)): DTS and IEC 61937 bursts in PCM ([disc.rs](src/demux/riff/disc.rs)) are cut by the distance between syncs, never by the size they declare. A packet's time is its place in the PCM,
  so silence before, between and after frames is part of the track.
- **ASF** ([asf.rs](src/demux/asf.rs)): times are rounded to milliseconds and belong to a frame that the decoder drops or has only a part of. `Clock` has the rules, measured on files from Windows' encoder.
- **MPEG transport streams** ([ts.rs](src/demux/ts.rs)) are for files; Blu-rays have a reader of their own. What the first PES packet holds counts, not the tables. Where these are
  missing or list no sound, `guess` finds MPEG audio, ADTS, AC-3, DTS and TrueHD by their frames. TrueHD and its AC-3 core share a PID, told apart by the PES header's
  extension (72 and 76).
- Not supported: free-format MPEG audio, ADIF, AAC in LATM or LOAS, several DTS presentations, TrueHD in bursts, encrypted ASF and TTA, Monkey's Audio before 3.80, Musepack before version 7,
  Opus in transport streams, FLAC, Speex and Vorbis in WAV, OGM's sound in Ogg, LZO and bzip2 in Matroska, MPEG-4 ALS, MP3-on-MP4.
- **Framers** ([src/demux/frames](src/demux/frames/mod.rs)) cut bare streams, and those in transport streams, DVDs and WAV, into packets. Written from the ETSI and ISO specifications. `params(codec, packet)` says what a packet tells
  of its stream.
  - DTS: a frame ends where the next sync word is, as the size in a core's header isn't to be relied on. Headers name extensions that aren't there, so `dts::format` decodes a packet to tell rate and channels.
  - MLP and TrueHD: only units with a major sync can be found, the others follow on from one. After a search a unit has no time of its own unless its data began with it.
  - A frame that the end cuts off isn't given.

## Tags ([src/tags.rs](src/tags.rs))

- Only the fields asked for change; what barfoo doesn't show or doesn't understand stays, with its raw bytes, and so does the audio, or the edit is refused. Never rebuild a tag from what was understood of it.
- All editors are barfoo's own: FLAC (`tags::edit_flac`), ID3v2 ([src/tags/id3.rs](src/tags/id3.rs)), APEv2 in WavPack ([src/tags/ape.rs](src/tags/ape.rs)), Ogg ([src/tags/ogg.rs](src/tags/ogg.rs)) and MP4
  ([src/tags/mp4.rs](src/tags/mp4.rs)). Lofty only reads the results in tests.
- MP4: whatever moves, every place in the file must follow: `stco`, `co64`, `saio`, `iloc`, `tfhd` with a base, `tfra`. `Plan::check` compares the finished copy with the original.
- Tags that fit are written over the old ones (`edit::patch`, which puts the old bytes back when a write fails); else a finished copy replaces the file (`edit::replace`). Links stay links.
- Whoever changes a file holds it with `edit::hold` from reading it to the end, and writes in place only into the handle it was read from (`edit::open`). Temporary names come from `edit::beside`.
- An MP3's tag keeps its version; only `rewrite` makes it 2.4. An ID3v1 tag's fields move into the ID3v2 or APEv2 tag with an edit.
- An MP3's tags count in the order ID3v2, APEv2, ID3v1, for the playlist ([src/demux/mp3.rs](src/demux/mp3.rs)) and for Properties (`mp3_info`) alike. An edit writes ID3v2 and takes the changed fields out of APEv2.
  iTunes' count of silence (`iTunSMPB`) is never shown and never removed.
- FLAC, WavPack, plain WAV and AIFF, MP3, Ogg, DSF and DFF have tag readers of their own. All else is read by `demux::open` with `Want::Tags` or `Want::Pictures`.
- A damaged tag never hides the sound: what comes before the damage is shown. Edits use the strict readers and refuse such a tag.
- Names are FFmpeg's; `tags::field_name` makes barfoo's of them.
- What isn't a number, as the track "A1", is stored under a name of its own in an M4A, and so is a rating: `rtng` is iTunes' advisory, and only changed where the file has it.
- `edits_of_real_files` (ignored; `BARFOO_TAG_FILES`, a folder of copies) tries real files.
- Discs and formats without tags of their own use an XML beside the file ([src/metabase.rs](src/metabase.rs)).

## Files out of reach

- A file, folder or barfoo.xml that can't be looked at is never taken for one that is gone: `vfs::missing` says so only where it is sure, and `art::images` and `vfs::walk` report errors. A share that is away also answers
  "not found" on Windows.
- Work on files in the window holds a job (`Ui::begin_job`), so that closing waits for the file under way. Closing again offers not to wait.

## MP3 and AAC encoding ([src/lossy.rs](src/lossy.rs))

- Through libavcodec's encoders, in the process. Never run `lame` or `ffmpeg` to encode. [src/mux/mp3.rs](src/mux/mp3.rs) and [src/mux/mp4.rs](src/mux/mp4.rs) write the files, which name their start and end exactly: what is decoded is
  as long as what went in.
- Tags for new files are made by `new_id3v2` in [src/tags/id3.rs](src/tags/id3.rs) and `new_ilst` in [src/tags/mp4.rs](src/tags/mp4.rs), with the names that editing uses.
- Android, Windows and macOS have LAME 4.1 with their libavcodec. A new version: `LAME=` in `android/native/build-deps.sh`; `lame=` in `mac/setup-deps.sh`; `version` in [vcpkg.json](windows/ports/mp3lame/vcpkg.json) and `SHA512` in
  [portfile.cmake](windows/ports/mp3lame/portfile.cmake). Then run `windows\setup-deps.ps1` again, which builds LAME and FFmpeg anew when these files changed, before `windows\build.ps1`, which does not notice old libraries.

## Blu-ray ([src/bluray.rs](src/bluray.rs), [src/bdsrc.rs](src/bdsrc.rs))

- libbluray only gives playlists, chapters and the clips' decrypted files. `bd_read` isn't used: it throws away units that are stamped a little before their clip, and says that a disc ends where a sector can't be read. A clip's path
  must have the system's own separators, or libbluray gives the file undecrypted.
- Never call `bd_open` but through `Handle::open`, one disc at a time: libbluray shuts libxml2 down after each opening, and another thread that is opening one then crashes.
- Every clip has a clock, a stream list and often an encoder's run of its own. `Title::stream_in` finds the listed stream in it, and its first packet tells what it holds, not the disc's tables: some list PCM as DTS.
- [stream.rs](src/bluray/stream.rs) gives each unit its place on the playlist. `Run` ends where units don't go on from each other: another clip, another rate, or something missing. One decoder gets one run.
- Stamps are rounded: up to `TICKS` is no gap, and `place_run` puts a run at its clip's start where it can, so that a sample has the same place after every seek. Longer gaps are silence.
- Sound may lie later in a clip's file than the picture it belongs to, and a clip with a still may have one entry point only: `Reading::place` goes back entry by entry, or halves the file by the stream's clock.
- `Disc` delivers everything in the format of the first sound heard in the song.
- In passthrough a TrueHD chapter ends at the last major sync before the next chapter, which sends what comes after it (`tail` in [spdif.rs](src/spdif.rs)). A title's last chapter is sent to its end.
- `Lease` keeps a disc open for 20 s for the next song, but not one that couldn't be read.
- `disc` in stream.rs makes a disc in memory for the tests, also the decoder's and HDMI's.

## DVD images and cue sheets ([src/dvd.rs](src/dvd.rs), [src/dvda.rs](src/dvda.rs), [src/dvdv.rs](src/dvdv.rs), [src/cue.rs](src/cue.rs))

- `dvd::kind` says what an ISO image is: use it instead of trying one kind after another.
- A file may be in several parts, each with a directory record of its own: many DVD-Audio images have the last sector of each 1 GB AOB apart. Leaving it out shifts all that follows.
- After a missing AOB or VOB nothing can be placed: tracks there give an error, not others' sound.
- The tracks of a DVD-Audio title may differ in rate, bits and channels: use `DvdaTrack::format`. `Title::sound` is the first track's.
- Some home-made DVD-Audio discs have times at half the speed, or none that move: `clock_of` finds out at the first seek.
- DVD-Audio encrypted with CPPM is refused (`dvda.rs`).
- The time of a DVD-Audio LPCM packet is that of the first audio frame (1/1200 s) to begin in it, not of its first sample: `Reader::before` in dvda.rs holds the difference.
- A DVD-Video chapter begins and ends by its packets' times: after a break between two cells `after_break` in decode.rs sets what remains of it anew.
- MLP takes few sectors where it is quiet: `dvda::Reader::seek` closes in on a time from both sides, however unevenly the sectors lie.
- What can't be read of a disc is in `left_out` and is reported, so that the listing isn't kept (`filecache`).
- DVD-Video's compressed streams are cut by `demux::frames`: a framer starts where a pack says that a frame with a time begins, and ends at a break between cells.
- Cue sheets with "gaps appended" have a track's TRACK line in the section of the file before: it belongs to the file where its INDEX 01 comes.
- `BARFOO_DVDA_SPEED=<iso>` with `cargo test reader_speed -- --ignored --nocapture` times the reader.

## SACD, DSF and DFF ([src/sacd.rs](src/sacd.rs), [src/dsdfile.rs](src/dsdfile.rs))

- Frames that can't be read are silence of their length, so that what follows keeps its time. A single wrong time code is told by the frames after it.
- A pause of up to 75 frames between two tracks belongs to the first one. Lengths and checksums count it.
- DSF and DFF files with harmless mistakes are read by what they hold. Those that contradict themselves about the sound are refused; `dsdfile::Reader::file` says why. Read are rates from 512 kHz to 98.304 MHz, up to 64 channels, DST
  up to 6 at 75 frames a second, and a DSF's blocks of 4096 bytes.
- Of a file's ID3 tags the last whole one counts, as editors add theirs behind. A DFF without one gets a tag made of its chunks DIIN and COMT.
- A DSF of channel type 5 with four channels is front left, right, centre and LFE, by Sony's specification. FFmpeg has it wrong.

## DLNA ([src/httpd.rs](src/httpd.rs), [src/profile.rs](src/profile.rs))

- `Server::choose` sends what the renderer's profile says it plays: the original file, else DSF, else WAV (`Profile::wav`). Without a
  profile, `untested_mime` and `UNTESTED_WAV` apply. Device quirks belong in a profile, not there.
- Profiles are JSON in `dlna-profiles/` beside `barfoo.db`, named by the device's UDN.
- A renderer reports PLAYING even when silent: only a listener's answer is certain (`heard`). Lost contact or a blocked port must never
  be recorded as an unsupported format.
- The window and the app share one format test ([src/formattest.rs](src/formattest.rs), `/api/test`). No track starts on the renderer meanwhile.
- `bytes=-n` gives the last n bytes. A Range that isn't understood, or that asks for several, gets the whole body.
- Connections end with `httpd::part`: closed with something unread, they would be reset and the end of the answer lost.
- `httpd::accept` serves the DLNA server and the app's API: at most 64 connections each, and a deadline for the whole request head. Never `thread::spawn` in an accept loop, as it panics when there is no thread to be had.
- On Windows a path from the app that leads to another machine is refused before the file system is asked, unless the library names it (`allowed` in [src/remote.rs](src/remote.rs)): looking at it would offer that machine the
  user's login.

## Windows

- [src/output_windows.rs](src/output_windows.rs) stands in for [src/output.rs](src/output.rs): change their interface together. `Out::Hdmi` is WASAPI
  exclusive mode, `Out::PipeWire` shared mode.
- A device for which nothing comes is stopped before it runs dry (`hold`), as in exclusive mode it may repeat its last buffer. One that goes away is opened again, and playing goes on from what was heard last
  (`reopen`). Shared mode follows the default device in the same way (`left_behind`). None of this was tried on a real device.
- Between two exclusive streams with as many bytes a second but another rate and number of channels (192 kHz in stereo, 96 kHz in quad), the mixer has the device for a moment (`open_anew`): AMD's HDMI driver gave
  loud noise otherwise.
- `a_device_plays_pauses_and_empties` needs an output that is on: run it with `--ignored`.
- `windows\setup-deps.ps1` once, then `windows\build.ps1` (`test` runs the tests, `-DaemonOnly` leaves GTK out), `windows\package.ps1`.
  `windows\build-native.ps1` takes the same arguments and builds for this processor alone, into `target\native`.
- `windows\package.ps1` packs from `CARGO_TARGET_DIR` when that is set, and only a barfoo.exe that has a window.
- `setup-deps.ps1` also builds a full `ffmpeg` program for the tests, into `barfoo-tests\` in the vcpkg folder; `-NoTests` leaves it out. Only `build.ps1 test` looks there, so it is never packaged.
- A symbolic icon GTK doesn't bundle needs an SVG in `windows/icons`.

## macOS

- [src/output_mac.rs](src/output_mac.rs) stands in for [src/output.rs](src/output.rs): change their interface together. `Out::PipeWire` is shared. `Out::Hdmi` takes the device over and sets its rate and format;
  samples pass Core Audio as floats, exact up to 24 bits. No passthrough. A device gets its old format back when it is let go of, but not between two tracks (`followed`). It may have several streams, each with
  formats of its own (`plan`).
- A second barfoo gives its files to the first, as on Windows ([src/ui/handover.rs](src/ui/handover.rs)): macOS sees to that only for what Finder opens.
- gdk-pixbuf reads BMP with a module, which `mac/bundle.py` packs with a list of its own (`loaders.cache`).
- `mac/setup-deps.sh` once, then `mac/build.sh` (`test` runs the tests). `BARFOO_ARCH=arm64` or `x86_64` builds for the other processor. `mac/package.sh` joins both apps to one installer.
  [mac.yml](.github/workflows/mac.yml) does all this on GitHub.
- `nothing_is_changed_on_the_way` needs the loopback device BlackHole (`BARFOO_LOOPBACK`, `--ignored`). Busy virtual Macs skip blocks: it tells these from changed samples.
- GTK draws with Cairo (`GSK_RENDERER`): with OpenGL the window is black on virtual Macs.
- The app is signed ad hoc only, so macOS asks before it runs for the first time.
- Not tried: real devices, more than two channels, Blu-rays and DVDs.

## Android app ([android](android))

**Phone output** (`Out::Phone`): the engine publishes each track (`Server::publish_phone`) and names it in `/api/state`; the app's
`PhonePlayback` service plays it and posts `/api/phone/report`. High quality is the original file when Android plays it and it is at most
16-bit stereo, else FLAC; Low is LAME V4. A seek in an encoded stream is a new one with `?start=`. In an original file the address stays the same up to the `?`, and the app seeks in the player it has.
A pause made on the phone holds there until barfoo says that it is paused, for 4 s at most.

**Player mode**: `EngineService` runs `barfoo daemon` on the device, shipped as `libbarfoo.so`, with the API on 127.0.0.1 only.

- Build: `android/native/build-deps.sh <abi>` once, `android/native/build-engine.sh <abi> [debug]`, then Gradle. ABIs: `arm64-v8a`, `armeabi-v7a`
  (32-bit devices; needs `rustup target add thumbv7neon-linux-androideabi`), `x86_64` (emulator). Needs rustup's toolchain in `~/.cargo/bin`.
- Release: `gradle assembleRelease`, then `android/native/sign-release.sh`. The user types the key's password; never ask for it. A debug
  build won't install over a release build.
- Output ([src/output_android.rs](src/output_android.rs)): System in stereo is AAudio. HDMI, and System with more channels, are played by the app's `AudioSink`
  through an `AudioTrack`, as a program without Java can't have several channels past the mixer, or IEC 61937. No USB bit-perfect mode.
  - [src/applink.rs](src/applink.rs) speaks with it over a local socket (`BARFOO_SINK`), each message answered, and names the ways to lay out the channels,
    best first; the app takes the first that Android plays. With too few speakers `convert::matrix` folds them.
  - `Link` closes with a message of its own (`X`), answered once the app has let go of the device: another output may be opened right after, and a bitstream needs the device for itself.
  - An `AudioTrack` says that it is at 0 as soon as it is stopped: `drain` waits by the clock.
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
  With the TV screen up it takes them itself. Pause and play are sent as what is wanted (`/api/pause` with `{"paused": true}` or `false`), never as a toggle: two quick presses would undo each other. Without the field it toggles.
- Try it on the emulator with `wm size 1920x1080`, `wm density 320` and `input keyevent DPAD_DOWN` and so on.
- Android, Windows and macOS use libavcodec with libopus, Linux libavcodec's own Opus decoder.
- The Android engine links libbluray.a directly. `build-engine.sh` refuses a dependency folder that still has libavformat.so: run `build-deps.sh` again.
- Emulator: the host is `10.0.2.2`. Running the arm64 engine there by hand needs `-C link-arg=-Wl,-rpath,<folder>`, and `barfoo convert` may
  crash in `libndk_translation.so` as it exits, after its files are finished.
- The 32-bit engine hasn't been run on a 32-bit Android: only its code, statically linked, on an A55 under Linux and in `qemu-arm-static`.
