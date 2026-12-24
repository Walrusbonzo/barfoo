# barfoo: notes for Claude

## FFmpeg: dynamically linked, not bundled

`ffmpeg-next` is built without its `static` feature, so barfoo links against the system's
FFmpeg shared libraries (`libavcodec`, `libavformat`, `libavutil`, `libswresample`,
`libavdevice`), plus `libbluray`. Check with `ldd target/release/barfoo`.

- Decoding is done by the distro's FFmpeg. A minor FFmpeg update is picked up without a
  rebuild. A major version change (new `.so` number) needs one.
- The binary is not portable to systems without a compatible FFmpeg.
- Make release builds with `./build.sh` (arguments go to cargo). A plain `cargo build --release`
  puts the home folder's path into the binary, in the crates' panic messages.
- `./check-personal.sh <files>` fails when a file, or an APK's contents, names a home folder.
  `build.sh`, `package.sh`, `build-engine.sh` (release) and `sign-release.sh` all run it.
- `./package.sh` makes the archive to give away, with [linux/README.txt](linux/README.txt) inside.
- Don't make FFmpeg static or add heavy crates without asking: keep the binary small. External tools (curl, ffmpeg) are run as subprocesses.

## What FFmpeg decodes vs what barfoo does itself

FFmpeg does all ordinary codec decoding and demuxing except FLAC, MLP, TrueHD, DTS-HD Master Audio, and WavPack with lossless integer PCM or DSD: ALAC, APE, TTA, TAK, WMA
Lossless, PCM; MP3, AAC, Vorbis, Opus, Musepack, WMA; AC-3, E-AC-3, lossy DTS (`dca`),
DSD, DST; containers such as Matroska, MP4, Ogg, DSF/DFF. Its spdif muxer builds
the IEC 61937 bursts for HDMI passthrough ([src/spdif.rs](src/spdif.rs)).

barfoo's own code covers what FFmpeg doesn't:

| Area | barfoo | FFmpeg |
|---|---|---|
| WavPack | Lossless integer PCM and DSD, playback and conversion ([src/wavpack](src/wavpack/mod.rs)), APEv2 via lofty | Hybrid and floating point playback; DSD to PCM |
| FLAC | Decoder, encoder and tag editor ([src/flac](src/flac/mod.rs), [src/flacsrc.rs](src/flacsrc.rs)) | Takes Ogg, Matroska and MP4 apart |
| SACD ISO | TOC, areas, disc text, DSD/DST frame extraction ([src/sacd.rs](src/sacd.rs)) | DSD to PCM |
| DST | Own decoder ported from libdstdec, the default ([src/dst.rs](src/dst.rs)) | Its `dst` decoder exists but isn't used by default |
| DVD-Audio ISO | ISO 9660, ATS title tables, AOB demux ([src/dvda.rs](src/dvda.rs)) | PCM decoding |
| MLP, TrueHD | Decoder ([src/mlp](src/mlp/mod.rs), [src/mlpsrc.rs](src/mlpsrc.rs)) | Cuts files and Blu-ray streams into access units |
| Dolby Atmos in TrueHD | Objects, metadata and renderer ([src/mlp/objects.rs](src/mlp/objects.rs), [src/atmos](src/atmos/mod.rs)) | None |
| DTS-HD Master Audio | Decoder ([src/dts](src/dts/mod.rs), [src/dtssrc.rs](src/dtssrc.rs)) | Takes the packets out; decodes DTS without the lossless part, and kinds barfoo doesn't have |
| Blu-ray | Playlists, chapters, streams via libbluray ([src/bluray.rs](src/bluray.rs)) | Demux through `bluray:` and decode |
| Native DSD over DLNA | DSF packaging on the fly, 5.0 padded to 5.1 ([src/dsdpad.rs](src/dsdpad.rs)) | None |
| Cue sheets | Parser ([src/cue.rs](src/cue.rs)) | Decodes the underlying file |
| MP3 repair | Frame scan and Xing/LAME rebuild ([src/mp3fix.rs](src/mp3fix.rs)) | None |
| ReplayGain | BS.1770 measurement ([src/rg.rs](src/rg.rs)) | Decoding |

Integer PCM from FFmpeg is passed through unchanged, left-justified in i32
([src/decode.rs](src/decode.rs)), which keeps lossless playback bit-perfect. Only float-output
codecs (lossy formats, DSD) are converted.

Adding folders only picks up the extensions in `AUDIO_EXTS` ([src/config.rs](src/config.rs)),
a narrower set than FFmpeg can decode.

## FLAC ([src/flac](src/flac/mod.rs))

- Never use FFmpeg's FLAC codec, libFLAC, `flac` or `metaflac` for FLAC: barfoo has its own port of
  libFLAC 1.5, in `src/flac`. Keep the file headers; the licence is `COPYING.Xiph`, which the
  Linux and Windows packages include.
- [src/flacsrc.rs](src/flacsrc.rs) joins it to barfoo: `Flac` for decoding, `info` for details, tags and
  pictures. A container's packets are put back together as a plain FLAC stream for the same
  decoder. A `.flac` file without a FLAC header is identified by FFmpeg, then decoded here.
- Seeking is exact to the sample. The first block's format counts, not the stream info's.
- The converter and the phone's FLAC stream encode in the process (`Pump::run_flac`).
- Tags are edited by `tags::edit_flac`: in place when the padding can take up the difference,
  else a copy that replaces the file. The time of change is kept. Metadata that can't be read
  with certainty is an error before anything is written.
- `barfoo verify <files>` checks decoding against the files' MD5s. It has eight files open at once and
  hashes them together with AVX2 or AVX-512VL ([src/flac/md5/many.rs](src/flac/md5/many.rs)), on one thread: about 1.5
  times as fast as one by one for FLAC, 1.15 for WavPack. On ARM they are hashed one by one. SIMD is chosen at run time on
  x86-64. The arm64 Android build, run on the x86_64 emulator
  (which translates ARM code), decodes, seeks, encodes and edits tags bit for bit as Linux does
  (2026-12-22).
- ARM's own code (2026-12-23), all with the portable path's results: two channels' prediction side
  by side when decoding ([src/flac/decoder/arm.rs](src/flac/decoder/arm.rs)); residuals, fixed predictors,
  autocorrelation with MD5 woven in, and Rice writing when encoding
  ([src/flac/encoder/arm.rs](src/flac/encoder/arm.rs)); CRC-16 with PMULL; MD5 in assembly. Loading a
  group ahead in the Rice reader was slower on every core but the A510: don't add it.
- A stream cut from a longer one keeps that one's frame numbers: where the length isn't given,
  positions and seeks count from the first frame (`Flac::first`).
- MD5 is in assembly on x86-64 ([src/flac/md5.rs](src/flac/md5.rs)), about 1,100 MB/s on the Zen 4, and
  the encoder hashes each block while it computes that block's autocorrelations
  (`md5::Deferred`, taken up in [src/flac/encoder/x86.rs](src/flac/encoder/x86.rs)): two chains at once
  on one thread. Against the code before, encoding takes 10% fewer cycles at level 0, 24% at
  level 5 and 9% at level 8. `barfoo verify` hashes with `flac::Md5` (40% fewer cycles); the
  `md-5` crate remains for disc identities and `dstbench`.
- On x86-64 left, right, mid and side go through the encoder together: their autocorrelations
  (`autocorrelation_four_lags`: a register per lag, a lane per signal, windowed on the way) and
  predictors (`compute_lp_coefficients_of_four`) are worked out side by side, up to order 12. What
  doesn't make up a four goes by pairs. Levels differ in what helps: at level 5 the MD5 alone sets the
  pace, so the windowing rides along with it (`along`); at 13 lags there are no registers left for
  that and it costs time. Two steps to a group of MD5 (`unit`) is best; eight is 5 to 8% slower at level 5.
- On ARM the four are two and two (`autocorrelation_two_lags`): with 32 registers the last 13 samples stay
  in them beside the sums, so a step loads one row. The MD5 isn't woven in there: that made the small
  cores 10 to 17% slower, and the large ones 3 to 6% at level 8. Only large cores with up to 9 lags (level 5) keep the
  pairs with the MD5 between. `arrangement` picks per frame, by `in_order`
  ([src/flac/cores.rs](src/flac/cores.rs), which WavPack asks too). Partition sums and Rice parameters are in NEON.
  Cycles against the version before 2026-12-23's x86 work: A76 level 8 10% fewer at 16-bit and 5% at 24-bit, level 5
  the same; A55 20 and 12%, level 5 15 and 11%, level 3 10%. A lone pair, as in stereo without mid and side, goes
  through the same kernel there (`Arrangement::two`). Not run on the phone's cores.
- On x86-64 the MD5 also goes with the fixed predictors' estimate (`fixed_best_predictor_hashing`) and the
  fixed residual (`fixed_residual_hashing`), four steps of eight samples to a group, up to order 8. Above that the
  autocorrelations have room for all of it. The input's range is checked while the channels are taken apart
  (stereo), and for 16-bit samples the partition sums are added up while the residual is made
  (`residual_pairs_and_sums`, 1% at level 8). Tried without gain: the partition sums beside the MD5, and taking the
  channels apart with intrinsics.
  Together, on the Zen 4: 5 / 5 / 2% less time at levels 0 / 5 / 8 with 16-bit, 3 / 6 / 0% with 24-bit. ARM gains from
  the single pass over the input: 0 to 1% on the A76, up to 3% on the A55.
- Zen 4 (2026-12-23), time against the version before: level 8 23% less at 16-bit and 20% at 24-bit, level 5 7
  and 5%, level 0 the same. AVX-512 is used for the 24-bit residuals (VNNI, 2%) and the fixed
  predictors' estimate (2% at level 5). VNNI for 16-bit residuals gains nothing. Not timed on a Zen 2.
- The Rice writer on x86-64 is assembly (`write_rice_groups`). Each append to the stream waits for the one
  before, so it appends four symbols at a time while they fit in 56 bits (up to parameter 11), else two.
  On made-up music (2026-12-23, Zen 4), levels 0 / 5 / 8 take 8 / 7 / 3% less time at 16-bit and 1 / 2 / 1% at
  24-bit than with the intrinsics before it.
- ARM's Rice writer is assembly too (`rice_writer!`): fours up to parameter 10, else pairs, and a group is appended
  while the next is prepared, the two lists of instructions woven by turns (`woven!`). Cycles at levels 0 / 5 / 8,
  2026-12-24: A55 8 / 4 / 0% fewer at 16-bit and 4 / 2 / 0% at 24-bit, A76 6 / 3 / 1% and 1 / 1 / 0%. Numbers in
  16-bit halves were no faster. Not run on the phone's cores.
- Time the encoder with `Encoder::new_seekable`: `Encoder::new` is for streams and makes no MD5.
- The Rice reader and the LPC restore loops are at the processor's limit: a hand-scheduled
  assembly copy of the LPC loop is no faster than the compiled one, 32 registers gain 2%, and an
  AVX-512 MD5 is slower than the scalar one. Don't add those. (2026-12-22, Zen 4 only, with the
  machine busy: differences under about 3% aren't certain.)

## WavPack ([src/wavpack](src/wavpack/mod.rs))

- barfoo's own port of WavPack 5.9.0 for lossless integer PCM and DSD, decoding and encoding. Hybrid
  (`.wvc` too) and floating point files still go to FFmpeg. Next in line: hybrid.
  Keep the file headers; the licence is `COPYING.WavPack`.
- The encoder's files are those of `wavpack --no-threads`, byte for byte, in all six qualities.
  Without that option `wavpack` 5.9 uses several threads, which changes its output.
- Single thread only, on purpose: the converter runs a track per thread.
- All of a block's predictors run in one loop, each a frame behind the one before it
  ([src/wavpack/wave.rs](src/wavpack/wave.rs)). The loops of `predict.rs` are the reference, and do the
  first and last frames. `wave::fan` tries the extra mode's 13 terms side by side.
- `wave` is written once over the `Vector` trait: AVX2 in [src/wavpack/x86.rs](src/wavpack/x86.rs), where the
  main loop and the entropy reader are assembly, and NEON in [src/wavpack/arm.rs](src/wavpack/arm.rs), where
  the entropy reader is. x86 without AVX2 takes the plain loops, and so do ARM processors without
  ARMv8.1's `rdm` and ARM's small in-order cores (`in_order`, asked for every block), which are faster
  with them; `BARFOO_WAVPACK=plain` forces them. Change all together:
  `vectors_do_as_the_loops_do` compares them.
- Damaged blocks play as silence, so what follows keeps its time. `barfoo verify` takes `.wv` files
  with a stored MD5.
- Zen 4, one thread, multiples of real time (2026-12-23), fast / normal / high / very high:
  decoding 1695 / 1460 / 1157 / 1059 at 16-bit and 765 / 668 / 525 / 481 at 24-bit; encoding 1269 / 1100 / 978 / 881 and 503 / 461 / 413 / 376, extra mode's
  highest quality 49 and 21.
  Official `wavpack` with its assembly, 16-bit: decoding 1101 / 843 / 601 / 475, encoding
  664 / 553 / 437 / 339, extra 13.
- On AVX2 the encoder's MD5 runs in the prediction loop (`Hashing` in x86.rs), 8 to 16% faster in the
  normal modes. MD5 is the straight line there and calls the frame: a jump from the frame to the next MD5
  steps is mispredicted nearly every time. In the loop that writes the numbers it gains nothing.
- The sums in `sum_words` and `sum_frames` take eight values at a time, and a stream's sample buffer is
  kept from block to block (new memory costs page faults). With these, encoding takes 6 to 8% less time than
  the figures above and decoding 3%. On an A76 and an A55 encoding
  takes 1 to 4% fewer cycles, and decoding under 1% and 1.5% fewer.
- The entropy writer for two channels is assembly (`Medians::write`): AVX2 and AVX-512 from one macro (`frame_writer!`), and
  NEON (`write_frames` in arm.rs). A frame's classes, medians, values and lengths are worked out as vectors; the
  word held back and the frame's first are appended in one go, their unary codes from a table (`words::CODES`). A class above
  3 or a possible run of zeros goes to the plain loop, frame by frame. A run can begin with a frame's second sample.
  `same_words` compares them all with that loop. One channel still takes the plain loop.
- Time for all of an encode against the version before (2026-12-24, made-up music): Zen 4 23 to 34% less, 20 to 31% with AVX2
  alone; the writer itself takes less than half. AVX-512 pays there (11% of the writer). On the tablet, with Android's allocator, A76 15 to
  21% less and A55 19 to 25%. Part of that is keeping the blocks' memory (`Stream::block`, `Entropy::done_with`), which gains little
  with glibc. The figures above are from before this.
- On ARM each median's vector holds both channels, so that all fits in 64-bit registers, which the A55 does two of at a time. The frame
  before is appended meanwhile, one instruction after every two (`woven_two!`). A jump out of such a list must come back
  right after itself, or it skips the other list's instructions.
- Extra mode's search: which preset is tried next depends on whether the last one won (about three
  in ten do), so `Step::ahead` picks the likeliest and `Pass::train_abreast` trains up to eight at once.
  Those not needed are dropped: the choice stays WavPack's. A delta of 0 trains on the whole block
  and can't join them. Half the time left is `wave::fan`, a fifth the trials' `steps`. At the highest quality
  an A76 takes 2 to 6% less time than before and an A55, with the plain loops, 7 to 9% less (2026-12-23), with
  the same files. On the A76 the plain loops take 15 to 22% longer than NEON.
- An AVX-512 version of `fan` is 6% slower on Zen 4: don't add one. The decoder mostly waits for its own
  last results, so wider vectors don't help it.
- On ARM the encoder's MD5 isn't woven into the prediction loop. Not run on a Zen 2 or Windows, and
  its speed there isn't known.

### DSD in WavPack ([src/wavpack/dsd.rs](src/wavpack/dsd.rs))

- Unpacked here; FFmpeg's DSD decoder makes PCM of it, as for SACD, with the same samples as when FFmpeg did
  both. A track holding it is listed as 8-bit at 352,800 Hz or more: `Track::is_dsd_wavpack`.
- Files are those of `wavpack --no-threads -m` for a DFF, without and with `-h`, but for the total length,
  which only the first block has here (and so the checksums). `reference_dsd` holds their MD5s.
- The converter keeps DSD as DSD when the target is WavPack and bits, rate, channels and gain are all left as the
  source's; anything else makes PCM. Its two higher qualities take the high mode. [src/dsdsrc.rs](src/dsdsrc.rs) reads
  the DSD: SACD ISO, DSF, DFF (DST too) and WavPack.
- Over DLNA, DSD64 with 2 to 6 channels goes out as DSF (`Frames::WavPack` in dsdpad.rs), not from cue sheets.
- A damaged block is silence (0x69) for its whole length, as `wvunpack` has it, so more is reported than by FFmpeg.
- Blocks don't depend on each other when decoding, so `Decoder::unpack_ahead` reads some ahead and decodes them
  together (`dsd::together`). A damaged block is decoded again by itself, when it is its turn. `read_bit`, `FastReader` alone,
  `write_plain` and `write_fast`'s Rust loop are the reference and the portable way.
- High mode, decoding: eight blocks, a lane each. Assembly ([src/wavpack/dsd/x86/lanes.rs](src/wavpack/dsd/x86/lanes.rs), AVX-512 with
  masks and 32 registers, or AVX2; [src/wavpack/dsd/arm/lanes.rs](src/wavpack/dsd/arm/lanes.rs)) behind one shell,
  [src/wavpack/dsd/lanes.rs](src/wavpack/dsd/lanes.rs). One channel without AVX-512, and on ARM, takes the Rust loop of
  [src/wavpack/dsd/vector.rs](src/wavpack/dsd/vector.rs), which is faster there.
- The order of the ARM step's instructions came from a search by a program, with the A55's costs as measured on it, not
  as published: it pairs a 128-bit operation with little else, and a 128-bit load or store issues alone. A step's filters go
  with the other channel's next step, and what they store must be well before it is loaded again. Changing a line by
  hand easily costs 10%: time both cores.
- Fast mode, decoding: on x86-64 eight blocks, a lane each, with divisions in 64-bit floating point
  ([src/wavpack/dsd/fast.rs](src/wavpack/dsd/fast.rs), from six blocks on); on ARM two by turns in assembly (`arm::read_fast`), which the small cores gain
  from too.
- Encoding: the fast mode does two blocks by turns, in assembly on x86-64 and on ARM's small cores (large ones run
  the compiled loop as fast). A table's entry holds a byte's start and share in one 64-bit number, so one multiplication
  gives both. In the high mode each block starts from the one before, but the filters know the bits beforehand, so both
  channels' run in a small vector beside the scalar range coder, woven in assembly. There the fast form is only made when
  `FastPlan::least` says it could win.
- All ways are compared by `dsd_together_as_one_by_one`, `dsd_damaged_together_as_one_by_one`, `dsd_encoders_agree` and
  `reference_dsd`; `dsd_together_without_avx512` does so for the AVX2 decoder on a CPU that has more. The ARM code depends on
  the core it runs on: run them on a large and a small one.
- Tried without gain: gathers, sixteen lanes with AVX-512 (a tenth less time, but twice the reading ahead), working out both of
  the next predictions before the bit is known (only mono gains), shifting two bytes at once out of the lanes, three or four
  blocks in the scalar fast mode. In assembly: table slots through registers instead of memory with AVX-512 (2 to 6% slower), eight
  lanes for ARM's fast mode (its dividers are slow), ARM's fast encoder on the A76, a NEON filter for one channel, AVX2 for one channel.
- Blocks' and tables' memory is kept (`Pool`, `Packer::tables`): Android's allocator maps anything over 64 KB afresh.
- One thread, DSD64 stereo made up by a modulator, through files in memory with the MD5, multiples of real time
  (2026-12-24): first port → Rust optimised → assembly. The first ones weren't measured again with the rest, and on the
  tablet's disc encoding is slower (A76, fast: 116):

| | fast decode | fast encode | high decode | high encode |
|---|---|---|---|---|
| Zen 4 | 152 → 238 → 313 | 243 → 308 → 376 | 36 → 123 → 145 | 34 → 53 → 68 |
| A76 | 109 → 132 → 164 | 88 → 128 → 156 | 20 → 29 → 42 | 17 → 21 → 30 |
| A55 | 42 → 42 → 52 | 33 → 39 → 55 | 7.2 → 9.4 → 11.5 | 6.1 → 7.3 → 10.0 |

- The official programs on the Zen 4, without MD5: decoding 117 / 30, encoding 215 / 31 (fast / high).
- Not tried on a real SACD, a real renderer, a Zen 2 or Windows.

## MLP and TrueHD ([src/mlp](src/mlp/mod.rs))

- A port of the Rust crate `truehd` 0.9.0 (Apache 2.0: keep the file headers, and `COPYING.truehd` in the
  packages), one decoder for both formats. FFmpeg's own is LGPL: it is a check to run,
  never a source to copy.
- [src/mlpsrc.rs](src/mlpsrc.rs) joins it to DVD-Audio tracks and `.mlp` files. The full set of channels is
  always decoded, in the order of FFmpeg's channel ids.
- Seeks go to the sample. A unit that can't be decoded is silence for its length, up to the next restart point,
  and is counted for the log; so is a restart header whose check says the samples before it were wrong.
- Matrices, output shifts and the matrices' quantisers count from the block that sets them, as in the crate.
  FFmpeg applies a unit's last ones to the whole unit. A restart begins with empty filters, where FFmpeg keeps
  the past. No sound stream should tell them apart, so the test's streams avoid both.
- `random_streams_as_ffmpeg` compares with FFmpeg on made-up streams that use every feature (two substreams,
  both filters, matrices with noise and bypassed bits, shifts, all 21 channel assignments, all rates);
  `ffmpegs_files_come_back` uses FFmpeg's encoder. Not tried on a real disc (2026-12-24).
- Rust optimised (2026-12-24), which ARM and x86-64 without AVX2 run. Two channels are predicted in one loop
  (`filter`, a version for each pair of filter orders), so one fills the other's wait for its last sample: 4 to 5%
  on Zen 4, 7 to 12% on ARM. Residuals come out of a register (`Run`), whose refill hardly lengthens the chain from
  one code's length to the next; that chain is what limits it. The checksum takes sixteen bytes a step, matrices skip
  zeros, and noise is only made when a matrix uses it (`quiet` counts what was left out).
- Decoder alone, one thread, multiples of real time, first port → optimised. FFmpeg's encoder: 16-bit stereo 44.1 kHz,
  24-bit 5.1 96 kHz. Made up like a disc, with matrices, noise and full filters: stereo 48 kHz, 5.1 96 kHz in
  two substreams:

| | encoded stereo | encoded 5.1 | disc-like stereo | disc-like 5.1 |
|---|---|---|---|---|
| Zen 4 | 962 → 1689 | 196 → 315 | 809 → 1296 | 125 → 207 |
| A76 | 480 → 863 | 77 → 125 | 409 → 692 | 60 → 93 |
| A55 | 158 → 243 | 31 → 45 | 132 → 192 | 20 → 31 |

- Tried without gain: a version of the residual loop for each number of channels (slower on the A55), matrices as
  sums over whole rows on ARM, keeping the compiler from moving the newest product in the filter's sum.
- `Mlp::read` gives 1024 samples or a little more at a time: a unit alone is as few as 40.
- What the assembly for both processors shares is in [src/mlp/fast.rs](src/mlp/fast.rs).
- x86-64 ([src/mlp/x86.rs](src/mlp/x86.rs), 2026-12-24): needs AVX2, BMI and MOVBE; `BARFOO_MLP=plain` forces the
  plain loops. Change both together: `assembly_as_the_plain_loops` compares them, damaged streams that pass the
  checksum included, with AVX-512 and without, and on ARM the loops for large and small cores, switching between them too.
  A third of its streams are `loud`: only those have more than 14 low bits, or output shifts to the right.
- Reading a residual can't take less than six cycles, as its length says where the next one begins. So one assembly
  loop (`rows`) reads a row and meanwhile predicts the one `BEHIND` (3) rows before, all channels in a vector. It has a
  version for each number of channels and of residuals between two refills. The taps are a ladder that is jumped into.
- The samples then go into columns, one for each channel, for the matrices (assembly: the compiler replaces
  `_mm256_mul_epi32` by a much longer sequence) and the output. The filters' past stays in vectors from block to block,
  and `Plan` is only made anew after a header.
- AVX-512 is used for its 32 registers, which save loads, and to have six channels in one vector: about 15% faster than
  AVX2 for 5.1 in one substream, 3% otherwise.
- Zen 4, decoder alone, handing on 1024 samples at a time as barfoo does, plain → AVX2 → AVX-512, same streams as above:
  1694 → 3290 → 3375, 322 → 643 → 749, 1286 → 2620 → 2700, 205 → 597 → 617.
- The noise is made 64 bits at a time (`make_noise`, for every processor): its bytes are a row of bits with a short rule.
- Tried without gain: tables with the low bits' number added in, to save a shift (100 KB of them). Two substreams read together: see
  TrueHD. Not tried: matrices by columns in the plain Rust. Not run on a Zen 2 or Windows.
- ARM ([src/mlp/arm.rs](src/mlp/arm.rs), 2026-12-24) has two sets of loops, asked for by `in_order` every 512 parts of
  substreams. Each kind of core is about 30% slower with the other's. A large core reads a row and meanwhile predicts the one
  before it. A small one reads a block, then predicts it two channels at a time, a version for each pair of filter orders.
- There the tables do have the low bits added in: an entry of four bytes is all that a residual needs. With eight bytes a small
  core lost the time again to cache misses, so only blocks with over 18 low bits under a code take those (`big`).
- What the A55 wants, as measured: a sum's `smlal` in cycles right after each other (else four cycles each), with a load
  beside each, never a store; an address ready a cycle before it is used; nothing that needs a load within three cycles of
  it, as all that follows waits too. Changing a line by hand easily breaks that: count cycles again.
- On the A76 the newest output is multiplied last (stereo 13% faster), as the next row waits for it.
- Matrices load a term ahead, one load beside each product. The output's shift, range check, check and interleaving are one
  pass, on x86-64 too, where that and sharing the code changed the speed by less than could be measured (3%, busy machine).
  On ARM `sqshl` notes in FPSR that a sample was out of range.
- Constants for the checksum must be `const`: the compiler worked them out for every unit, 1,200 cycles each time.
- Cycles a row, user time only, plain Rust → assembly, on the same streams as above with units already in the cache, and what
  that makes in multiples of real time at the full clock (2.96 and 1.79 GHz):

| | encoded stereo | encoded 5.1 | disc-like stereo | disc-like 5.1 |
|---|---|---|---|---|
| A76 | 75 → 41 (1650) | 166 → 87 (355) | 85 → 49 (1260) | 240 → 118 (262) |
| A55 | 160 → 95 (425) | 345 → 197 (94) | 190 → 113 (330) | 528 → 255 (73) |

- Not run on the phone's cores.

### TrueHD (2026-12-24)

- The largest set of channels is decoded, up to 7.1. The fourth substream (Atmos's objects) is passed over unless Atmos is rendered (see below), and the gain for
  quiet listening isn't applied. Passthrough ([src/spdif.rs](src/spdif.rs)) has no part in this and stays FFmpeg's.
- Every substream of up to six channels (`fast::CHANNELS`) goes through MLP's assembly, however many the stream has: 7.1 is
  2, 4 and 2 as a rule. A larger one is read by the plain loops and put into the columns (`Fast::take`). The output takes
  eight channels in vectors, and matrices of 9 and 10 terms have `many_terms` (intrinsics on x86-64).
- The second kind of noise is one more term of a matrix, from a column of its own (`fill`), and is made 64 bits
  at a time from the first kind's row of bits (`draw`).
- Cycles a row, one thread, first port → Rust optimised → assembly (2026-12-24), on made-up streams, and multiples of real
  time for Zen 4 before the last step:

| | 5.1 48 kHz, noise | 7.1 48 kHz | 7.1 48 kHz, noise | 7.1 96 kHz |
|---|---|---|---|---|
| Zen 4 | 230 → 113 (890) → 106 | 256 → 116 (840) → 116 | 372 → 149 (670) → 140 | 247 → 100 (495) → 100 |
| A76 | 273 → 154 → 144 | 277 → 153 → 153 | 430 → 231 → 186 | 271 → 130 → 129 |
| A55 | 838 → 342 → 331 | 637 → 386 → 385 | 1087 → 571 → 432 | 578 → 309 → 308 |

- Without vectors (`BARFOO_MLP=plain`) only noise got faster, by 9%: the rest of the matrices' time is the multiplications.
  7.1 without noise is about 3% slower there.
- The last step: matrices of 9 terms (on ARM 10 too) and ARM's `fill` in assembly. On x86-64 10 terms stay intrinsics, for want
  of registers. The noise is a matrix's last term from its header on: adding it to a copy for every block held a wide
  load up behind a narrow store, 8% of the time with noise on Zen 4.
- Tried on x86-64 without gain on the whole: reading the first two substreams in one loop, each with its own chain, and
  predicting them as one. The loop took a fifth less time and 5.1 7% less, but what it needed around it cost stereo 4 to 5% and
  7.1 2%. Not tried on ARM.
- How many channels there are is learnt from the restart header of the last substream decoded.
- Where streams were joined, a unit can come again with the same time: it is decoded and not heard (`End::again`).
- After a seek in a transport stream FFmpeg gives the first sync point the time of its packet's first unit, up to 11 ms off as
  measured. `Mlp::look_ahead` reads 64 units and takes the time from the later ones, which also puts right Matroska's rounding
  to a millisecond. Seeks were to the sample in `.thd`, `.mka`, `.mkv`, `.m2ts` and a made-up Blu-ray folder of two clips.
- `random_truehd_as_ffmpeg` compares with FFmpeg. It doesn't decode a set of eight that leaves out the second substream: that
  was compared with the crate itself, outside the repository, on 600 streams.
- `Fast::columns` must begin at a whole cache line: when it didn't, the A55 took up to 19% longer.
- Against MLP alone before TrueHD (cycles): within 2% but for stereo without noise, which takes 2 to 5% more.
- `zip(array)` moves the whole array first: `zip(&array)` in anything that runs for every block.
- Not tried on a real disc, a real TrueHD file, the phone or Windows.

## Dolby Atmos ([src/atmos](src/atmos/mod.rs))

- Only in TrueHD, and only when the setting `atmos` (Settings > Outputs, the app's Player settings, `BARFOO_ATMOS`) names a
  layout of `atmos::LAYOUTS`: headphones, 2.0, 5.1, 7.1, 5.1.2, 5.1.4, 7.1.2, 7.1.4. Off is the default and stays bit for bit
  the ordinary channels, through MLP's fast paths. It counts for every output and for the converter. Passthrough has no part in it.
- [src/mlp/objects.rs](src/mlp/objects.rs) (from the crate `truehd`) decodes the fourth substream's up to 16 channels, a bed and
  objects; [src/mlp/oamd.rs](src/mlp/oamd.rs) (from the crate `oamd` 0.1.3, Apache 2.0 as well, credited in `COPYING.truehd`) reads
  where they are. Both came out the same as the crates on 1,500 made-up streams with every matrix feature, compared outside the
  repository (2026-12-24); `objects_as_truehd_has_them` holds a checksum of the first 300. Samples beyond 24 bits are clipped here.
- The renderer is barfoo's own: Dolby's isn't published. It goes by ETSI TS 103 420 for the metadata and ITU-R BS.2127-1 (7.3.10,
  7.3.11) for the panner, but for how a large object's inside and walls are joined: as the standard has it, far walls made jumps.
- Its own choices, as no source tells: surrounds 3 dB down in stereo and heights 3 dB down where there are no height speakers;
  divergence moves half a room's width; gains change over 32 samples at least; an object from outside the room is at its wall.
- Read but not used: the streams' own levels for smaller layouts (which layout each is for isn't stated), the screen's size, and
  the headphones' near and far modes. A stream with sound fields (ISF) plays its ordinary channels.
- Headphones ([src/atmos/ears.rs](src/atmos/ears.rs)): 16 speakers around a ball for a head (Brown and Duda), equalised so that the
  front stays as it is, one short filter for each speaker and ear. No measured heads, no room. Only judged by tests, not by ear.
- `Renderer::render` works at a quarter of the level, for headroom; `Limiter` in `Mlp::read` brings it back and turns it down around
  peaks. It holds 4 ms back, so a read must give more than that. Without peaks, a bed for the very speakers there are is exact.
- Seeks begin 0.25 s earlier, as objects are silent until their first metadata.
- `config::with_atmos` sets the choice for a thread: the disc probe turns it off, as ISO Track Loading must see the disc's channels.
- FLAC and AAC hold 8 channels: more, and heights in AAC, are mixed to 7.1. `convert::fold` knows the height channels. ALSA refuses
  a layout with heights when the device's own map has none, rather than play them elsewhere.
- Portable Rust only for the fourth substream and the renderer, optimised 2026-12-24. One thread, 16 channels at 48 kHz, made up,
  decoding and rendering together, multiples of real time, first version → optimised:

| | objects only | 2.0 | 5.1 | 7.1.4 | headphones |
|---|---|---|---|---|---|
| Zen 4 | 97 → 114 | 86 → 104 | 78 → 100 | 72 → 96 | 51 → 84 |
| A76 | 41 → 51 | 36 → 43 | 34 → 41 | 32 → 39 | 21 → 35 |
| A55 | 13 → 17 | 11 → 14 | 10 → 13 | 9 → 12 | 4.6 → 9.9 |

- What paid: residuals out of a register as in `Substream::residuals`, with a row's bypassed bits in one number; channels predicted
  in pairs (`predict_all`, shared with the ordinary substreams); a matrix loop for each number of terms (`Terms::apply`), with the
  terms listed when the header changes them. In the renderer: no calls to libm (`quarter`, `powers`), samples converted once for all
  speakers, only the grid points an object reaches, and a limiter that does nothing but shift while nothing is too loud.
- `Ears`: speakers on either side go through two filters, for their sum and their difference, instead of four, and `convolve` keeps
  32 sums in registers. A filter's end is cut where it is more than 120 dB down; at 100 dB it was 3% faster and less exact.
- Decoded objects are the same bits as before. Rendered for speakers they differ from the first version by at most 1 in 24 bits,
  for headphones by up to 88 of 8.4 million, about 100 dB below the sound.
- Inlining matters for the ordinary channels too: `predict` must be in place everywhere, `predict_all` only on ARM (9% there, but 2%
  slower on Zen 4). Clearing a buffer of `MAX_UNIT` for every object cost the A76 6% in stereo: `render` lends one.
- Not tried: a real Atmos stream (none at hand), a real disc, speakers with heights, listening, running on Windows or in the app on a device (its tests pass on the tablet's
  A76 and A55, the Android engine builds, and the app's code compiles; its new menu wasn't looked at).

## DTS-HD Master Audio ([src/dts](src/dts/mod.rs))

- A port of the decoder in the Rust crates `karbon-audio` and `karbon-audio-lgpl` 0.3.6, which follows FFmpeg's by foo86.
  **These files are LGPL 2.1 or later**, unlike the rest of barfoo: keep the file headers, and `COPYING.DTS` in the packages.
  Here FFmpeg's own source may be followed too.
- First version (2026-12-24), portable Rust only. On the 7.1 clip about 80 times real time on the Zen 4, one thread, where
  FFmpeg's makes about 93. No optimisation or assembly yet.
- Only for streams with the lossless part (FFmpeg's profiles MA, MA + X and IMAX): `dtssrc::is_lossless`. The core is decoded in
  fixed point, with XCH and XXCH, as the lossless part is the difference to it; X96 is only used where a packet's lossless part is
  missing. Lossy DTS, DTS-HD High Resolution and Express stay with FFmpeg, and so does a stream found to be of another kind (XBR
  beside the lossless part, say): `Dts::new` gives None and the file is opened again. DTS:X objects aren't decoded, and passthrough
  has no part in this.
- With more channels than the core's, and those as differences to it, the first packet after a start or a seek has only the
  core's sound, as FFmpeg has it. So seeks begin `PREROLL` earlier.
- A lossless frame may reach into the next packet (`Xll::kept`). A damaged packet has the core's sound or silence for its length
  and is counted. After a header that couldn't be read, `Xll::known` keeps the half-read layout from being used.
- Two numbers of the crate's tables were wrong in their last digits (`MOD64_A` and `MOD64_C` in tables.rs, the last of each).
  FFmpeg's are right.
- Tests ([src/dts/tests.rs](src/dts/tests.rs)) make up streams with every feature and compare with FFmpeg in its exact mode
  (`AV_CODEC_FLAG_BITEXACT`): `random_cores_as_ffmpeg`, `random_lossless_as_ffmpeg`. `BARFOO_DTS_ROUND` runs a single one.
  `files_as_ffmpeg` (ignored) takes real files from `BARFOO_DTS_FILES`; FFmpeg's four sample clips came out the same.
  Not compared, as FFmpeg can't: more than two XXCH channels, and an LFE in core frames of 256 samples, whose past it copies
  over itself (with that mistake copied, barfoo gave the same).
- Seeks were to the sample in `.dts`, `.mka`, `.m2ts` and a made-up Blu-ray folder of two clips. Not tried on a real disc, on
  ARM (the Android engine builds) or on Windows.

## MP3 and AAC encoding ([src/lossy.rs](src/lossy.rs))

- Both go through the FFmpeg libraries, in the process (`Pump::run_lossy`): LAME as FFmpeg's
  `libmp3lame` encoder, and FFmpeg's own `aac`. Never run the `lame` program or `ffmpeg` to
  encode.
- Files are written by FFmpeg's `mp3` muxer (ID3v2.4, Xing/LAME header with the padding) and
  `ipod` muxer (M4A); the phone's MP3 stream is the encoder's bare frames.
- Checked against the programs they replace (2026-12-22, Linux): MP3 decodes to the same samples
  at CBR 320, V2 and V4, and AAC files are the same bytes, 4.0 and 5.1 included.
- MP3 tags come from `tags::ffmpeg_pairs`, as the tag editor writes them: every field is kept,
  and the comment is a TXXX frame, not COMM.
- The FFmpeg must have `libmp3lame`. Android and Windows have LAME 4.1, static inside libavcodec:
  - Android: `build-deps.sh`. A new version in its `LAME=` line rebuilds LAME and FFmpeg.
  - Windows: barfoo's own vcpkg port ([windows/ports/mp3lame](windows/ports/mp3lame/portfile.cmake)),
    as vcpkg's is still 3.100; `setup-deps.ps1` puts it before vcpkg's. For a new version, change
    `version` in its `vcpkg.json` and the `SHA512` in its `portfile.cmake`. Not run on Windows yet
    (2026-12-23), so the libraries there need rebuilding first. From Linux, vcpkg's scripts
    accept the port, and LAME's Windows file list builds with MinGW and encodes under Wine.
- On the Android emulator (2026-12-23), as x86_64 and as arm64 under translation: the tests pass,
  and files are as close to the original as Linux's with the same LAME. They aren't always the same
  bytes, probably because other vector code rounds differently. The app plays the
  Low quality stream, with pause, seek and the next track. Not tried on a real phone.

## Configuration

No personal paths or device names in the code. Machine-specific settings (library folders,
ALSA device, DLNA renderer) are edited in the Settings window ([src/ui/settings.rs](src/ui/settings.rs),
right-click > Settings) and stored in `~/.config/barfoo/config` by
[src/config.rs](src/config.rs); `BARFOO_LIBRARY`, `BARFOO_DEVICE` and `BARFOO_RENDERER`
override them. New options go in a tab of the Settings window. Everything else stays fixed in
code.

## Machines barfoo has to run on

One binary per architecture, no `target-cpu=native`: CPU-specific code is chosen at run time.

- x86-64 with AVX-512 (Zen 4): the development machine.
- x86-64 with AVX2 but no AVX-512 (Zen 2).
- aarch64 Linux and Android: none of the x86 code paths apply. Both large cores and small in-order
  ones matter.

No closures with vector instructions in them (`array::map`, `from_fn`) in a hot loop: whether the compiler
puts them in place changes with unrelated code, and when it didn't, extra mode ran at a quarter of its speed and
the eight-frame DST decoder at half. Use macros or plain loops.

Any x86-only or ARM-only fast path needs a portable path beside it that stays correct and reasonably fast.

ARM speeds, one thread, multiples of real time before and after the ARM work of 2026-12-23, on a
2.96 GHz Cortex-A76 / a 1.79 GHz A55 (WavPack and FLAC 44.1 kHz 16-bit unless given):

| | A76 | A55 |
|---|---|---|
| DST stereo | 12 → 30 | 2.5 → 6.3 |
| DST 5.1 | 4.0 → 11.5 | 0.8 → 2.0 |
| WavPack decode, normal / very high | 453 → 624 / 164 → 282 | 133 → 160 / 43 → 86 |
| WavPack encode, normal / very high | 314 → 378 / 157 → 188 | 100 → 103 / 40 → 56 |
| FLAC decode with MD5, level 5 | 1260 → 1431 | 373 → 509 |
| FLAC decode with MD5, 24-bit/96 kHz level 8 | 339 → 492 | 117 → 169 |
| FLAC encode, level 0 / 5 / 8 | 957 → 1158 / 475 → 734 / 129 → 224 | 333 → 396 / 130 → 153 / 30 → 40 |

Phones change their clock all the time: compare cycles there, not times. Tests and outputs were also
checked on a Cortex-X3, A715 and A510.

## Windows

- [src/output_windows.rs](src/output_windows.rs) stands in for `src/output.rs` there, with the
  same public interface: change both together. `Out::Hdmi` is WASAPI exclusive mode (bit-perfect,
  IEC 61937 passthrough), `Out::PipeWire` is shared mode (the device name `system`).
- Build with `windows\build.ps1` (tests: `windows\build.ps1 test`), after `windows\setup-deps.ps1`
  has built FFmpeg, libbluray and GTK once. `-DaemonOnly` leaves GTK out. vcpkg's FFmpeg has no
  libbluray option, so the setup script adds it.
- Run helper programs through `config::tool`, so they don't open console windows.
- A symbolic icon GTK doesn't bundle needs an SVG in `windows/icons`.
- `windows\package.ps1` makes the 7z to give away. No build may hold the user's name or home
  folder: `build.ps1` strips source paths from the program, the libraries are built outside the
  home folder, and the packaging stops if it finds one.

## DST decoder ([src/dst.rs](src/dst.rs))

- Three versions of the bit loop, chosen at run time: assembly for x86-64 with AVX2 (+BMI/LZCNT),
  [src/dst/x86.rs](src/dst/x86.rs), assembly for 64-bit ARM, [src/dst/arm.rs](src/dst/arm.rs), and portable
  Rust (`stretch`). `BARFOO_DST=plain` forces the portable one. They share one layout (`Work`,
  `ChanWork`) and must decode the same bits: change them together.
- `DstFrames` decodes eight frames at once, a lane each, on x86-64 with AVX2 or AVX-512
  ([src/dst/many.rs](src/dst/many.rs)): frames don't depend on each other. Playback, conversion and the DSF stream
  use it, reading that far ahead; the first frame after a seek in the DSF stream is done alone. With fewer than
  five frames, and everywhere else, it goes one by one through the versions above, and must give the same
  bits and errors (`together_as_one_by_one`).
  Zen 4, stereo / 5.1: 105 / 29 times real time against 50 / 20 for the assembly. AVX2 alone is 3 to 4% slower
  than AVX-512. 5.1 is held back by memory: eight frames' `Rows` are about 190 KB.
- Tried for that and slower: two frames interleaved in one thread's scalar assembly (1.28 times in
  stereo, nothing in 5.1), prefetching `Rows`, and keeping half of `Rows` by symmetry.
- The far part of a prediction comes from sums made four bits at a time out of precomputed `Rows`
  (portable and ARM). The x86 assembly multiplies instead (`AHEAD`): with `Rows`, 5.1 was slower.
- `barfoo dstbench <sacd.iso> [frames] [stereo|multi]` times the decoder on frames held in
  memory and prints an MD5 of the output. The MD5 must not change when the decoder does.
- `cargo test dst::` checks that the versions decode the same bits, against fixed checksums that
  came from the decoder before the assembly (frames in several segments included).
- Zen 4, made-up frames of 128-coefficient filters, stereo / 5.1, multiples of real time
  (2026-12-23, idle): assembly 50 / 19, portable 46 / 15. Such frames need code for all their bits:
  with less, the end is decoded from zeros, by the portable loop. Not timed on a real disc since.
- The x86 gain comes from where the far predictions are worked out: one channel's after every fourth
  bit, filling the time spent waiting for the arithmetic decoder (about 11 of the 15 to 18
  cycles a bit takes). In one lump at the start of a group they save little, and intrinsics in
  the same order gain less than assembly, as the compiler reorders them and spills registers.
- Neither cache limits the assembly, nor did they the AVX2 loop before it: under 0.02 first-level
  data misses a bit in 5.1, over 99% of operations from the op cache. The reorder buffer never
  fills either. (The portable version's weren't counted.)
- An AVX-512 (VNNI) build of the sums is slower than AVX2 on Zen 4: don't add one.
- Calls or panics inside the Rust loop push its state onto the stack and cost a lot.
- FFmpeg's `dst` decoder gives the same bits on frames in one segment, which is all it supports.
  It differs where a probability table has a single entry: it reads that entry from the frame,
  barfoo takes 128 without reading, as libdstdec does.
- On ARM, 64-bit multiplications held up the A76's only multiplier: the assembly uses 32-bit ones.
  Reading the near table before the newest bit is known made stereo slower.
- The assembly hasn't been built on Windows or run on a Zen 2.

## DLNA device profiles ([src/profile.rs](src/profile.rs))

- `Server::choose` ([src/httpd.rs](src/httpd.rs)) sends what the renderer's profile says it plays:
  original file, else DSF, else `Profile::wav`. Without a profile it uses `untested_mime` and
  `UNTESTED_WAV`, fixed rules from a Sony TA-AN1000. New device quirks belong in a profile, not there.
- Profiles are JSON in `dlna-profiles/` beside `barfoo.db`, named by the device's UDN.
- A renderer reports PLAYING even when it is silent, so only a listener's answer is certain
  (`heard`). Lost contact or a blocked port must never be recorded as an unsupported format.
- The window and the app share one test, held by [src/formattest.rs](src/formattest.rs) and served as
  `/api/test`. It outlives the window, and answers carry the question's number so that a late one
  is refused. The engine won't start a track on the renderer while a test runs.
- `discover` falls back to any renderer it finds; the test refuses one whose name doesn't match.

## Phone output (companion app)

`Out::Phone` plays on the phone whose app chose it (`client` id). The engine plays nothing
itself: it publishes each track on the httpd server (`Server::publish_phone`) and names it in
`/api/state` under `stream`; the app's `PhonePlayback` foreground service polls that (every half
second, every two with the screen off, and at once after telling the engine something), plays it
with Android's MediaPlayer and posts `/api/phone/report` (position, paused, ended, error).
Quality High sends the original file when Android plays it and it is at most 16-bit stereo,
otherwise FLAC 16-bit stereo at 44.1/48 kHz; Low is LAME V4. Encoding is `convert::stream`
(the converter's pipeline into barfoo's FLAC encoder or LAME, in the process). Encoded streams have no length, so a
seek is a new stream with `?start=`. Test on the emulator: the host is `10.0.2.2`.

## Android Player mode (proof of concept)

The companion app opens on a mode choice: Remote Control (the app controls a barfoo elsewhere)
or Player, where barfoo itself runs on the device. The engine is `barfoo daemon` built for Android, shipped as
`jniLibs/<abi>/libbarfoo.so` and started by `EngineService` ([android/app/src/main/java/org/barfoo/remote/Engine.kt](android/app/src/main/java/org/barfoo/remote/Engine.kt))
with `BARFOO_LISTEN=127.0.0.1` (no mDNS, and the API can't be reached from the network; the media server for DLNA listens on every interface) and
`BARFOO_OUTPUT=pipewire`; the app's usual screens drive it over the same API.

- Build: `android/native/build-deps.sh <abi>` once (FFmpeg, libbluray, libsoxr, libsmb2 and
  libnfs into `~/Android/barfoo-deps`), then `android/native/build-engine.sh <abi> [debug]`,
  then Gradle. ABIs: `arm64-v8a` (devices), `x86_64` (emulator). Needs rustup's toolchain in
  `~/.cargo/bin`: the system Rust has no Android std.
- The release engine goes to `src/main/jniLibs`, a debug one to `src/debug/jniLibs`, which only
  debug APKs take, so a release APK never holds a debug engine.
- Release APK: `gradle assembleRelease` in android/, then `android/native/sign-release.sh`, which
  signs it with `~/.android/barfoo-release.p12` into `dist/barfoo-<version>.apk`. apksigner asks
  for the key's password (the user types it; never ask for it). The Pixel runs release
  builds: a debug build won't install over them.
- Output: [src/output_android.rs](src/output_android.rs), AAudio, same interface as output.rs. No passthrough yet,
  no USB bit-perfect mode yet (Android 14's mixer attributes are set from Java). More than two
  channels are downmixed to stereo there with `convert::matrix` (as the converter does), not
  by Android's mixer.
- SMB: paths `smb://server[:port]/share/...`, read by libsmb2 ([src/smb.rs](src/smb.rs)); FFmpeg opens them through
  `io_open`/`io_close2` ([src/vfs.rs](src/vfs.rs)), so tags, probing and decoding need no other change.
  Logins are `smb_login = //server/share | user | password` in the settings. Never call
  `smb2_disconnect_share` after a failed call: destroying the context is enough and is safe.
- Device storage: folders by path, which needs All files access (ISOs and cue sheets aren't media).
- libbluray is built static (with libudfread) into libavformat and barfoo; no BD-J. A Blu-ray
  ISO on a share is opened with `bd_open_stream` (blocks read from the share) and FFmpeg reads its
  playlist through `BdStream` in bluray.rs, as its own `bluray:` protocol would. `vfs::Remote`
  reads 1 MiB ahead of small reads: libbluray asks for 6 KiB at a time.
- Code that reads files itself (SACD, DVD-Audio, cue sheets, DSF packaging, the DLNA server's
  original-file delivery, WavPack tags, disc XML) goes through `vfs::File` / `vfs::read` /
  `vfs::is_file`, never `std::fs`, so it works on shares. Not yet on shares: Blu-ray folders,
  folder art, writing tags or disc XML.
- libsoxr 0.1.3 (as on Linux) is built static into libswresample, so DSD→PCM and other
  resampling match Linux: SACD output is bit-identical on the x86_64 emulator. Not checked
  on ARM, where soxr's float code may round differently.
- FFmpeg finds libsoxr by `-I`/`-L` paths relative to its build folder: FFmpeg keeps its
  configure options in libavutil, so absolute ones would hold the home folder. (`LIBRARY_PATH`
  doesn't work: clang ignores it when cross-compiling to ARM.)
- NFS: paths `nfs://server/export/...`, read by libnfs ([src/nfs.rs](src/nfs.rs)), v4.2, 4.1, 4.0, then 3. The
  export isn't in the path, so `nfs_export = //server/export` lines say where each ends. SMB and
  NFS files are both `vfs::Source`s; `vfs::Remote` keeps the position and reads 1 MiB ahead.
  The server must accept unprivileged ports (Linux exports: `insecure`): apps can't bind below 1024.
- libnfs's timeout covers requests, not connecting: `nfs::Conn::reachable` checks port 2049
  answers within 5 s first, or a mount waits for ever when packets are dropped (Android drops
  a background app's, so test engines started by hand with the app in the foreground).
- Share connections are pooled (`vfs::Pool`, a minute idle at most); when a pooled one is lost
  (`vfs::Failure::Lost`) the request is made again on a new one. An answer such as "no such file"
  (`Refused`) is final and keeps the connection. Listing a folder costs a round trip, not a mount.
- The app changes the engine's settings file and then calls `POST /api/reload`, so adds and
  playback carry on; it restarts the engine only if that call fails.
- `EngineService` starts the engine again when it stops by itself (a crash, or Android ending
  it): after 1 s, then 2, 4, 8 and 16 s while it keeps stopping within a minute of starting.
  After five such stops it gives up and logs "engine keeps stopping: giving up".
- The engine prints `barfoo: busy` and `barfoo: idle` when it starts or stops having something to
  do (`Headless::busy`: playing, adding, testing formats). `EngineService` reads them and holds
  its wake and Wi-Fi locks only while busy and for 30 s after. The engine's loop sleeps until
  something happens: what it must react to goes through `remote::Wake`.
- Player mode's ⋮ → Settings… holds DLNA devices (`POST /api/dlna/search`, `/api/dlna/forget`:
  the same search and merge as the Linux Settings window, `dlna::merge`), Music sources, ISO
  Track Loading (`GET`/`POST /api/iso`, saved with `isoformat::save` as the window does; with
  Multi-channel and Stereo ticked the app shows one list, `isoformat::combined`, whose
  arrangement is kept as `iso.order` and split back into the two lists). Each
  DLNA device has its own Test formats button, which opens the test for that device only.
  `EngineService` holds a multicast lock for the DLNA search. Player mode's outputs are "This
  device" and the found renderers by name: no generic DLNA entry.
- The app uses its own colours (`LightColors`/`DarkColors` in Ui.kt), not Android's wallpaper
  colours, which can be too faint: keep white text on the primary blue at 4.5:1 or better.
- Code that checks a track's file is there uses `vfs::exists`, not `Path::exists`, or every
  file on a share looks missing.
- Android lacks the helper programs for some tag operations.
  Converting to FLAC, WavPack, MP3 and AAC and editing FLAC and WavPack tags work from
  the command line (`barfoo convert`, `tag`, `util`), but the app has no screens for them.
- Running the arm64 engine by hand on the x86_64 emulator: the translator ignores
  `LD_LIBRARY_PATH`, so link a test build with `-C link-arg=-Wl,-rpath,<folder on the device>`.
  `barfoo convert` often crashes there as it exits, in `libndk_translation.so`, after its files are
  finished: that is the translator, not barfoo.
