<p align="center"><img src="assets/barfoo.svg" width="96" alt="barfoo"></p>

# barfoo

**A simple but powerful audio player in Rust, for Linux, Windows, macOS and Android.**

barfoo is a bit-perfect music player in the spirit of foobar2000 and DeaDBeeF: a fast
playlist-centred window, a single executable, and no plugin system or settings
maze. On its exclusive and network outputs your audio reaches the DAC or amplifier unchanged wherever the
device takes it: barfoo doesn't resample, mix or apply volume unless you ask it to.

## Highlights

- **Comprehensive playback support**: FLAC, WAV, AIFF, ALAC, APE, WavPack, TTA, TAK, MP3,
  AAC, Ogg Vorbis, Opus, Musepack, WMA, DSF/DFF (including DST), AC-3, E-AC-3, DTS, DTS-HD,
  TrueHD/MLP, Matroska audio and cue sheets.
- **Disc image playback**: SACD, DVD-Audio, DVD-Video and Blu-ray ISO images play directly, with no
  ripping or extraction step.
- **Bitstreaming over DLNA to networked amps**: barfoo streams to DLNA/UPnP renderers on your
  network, including **native multichannel DSD**.
- **HDMI bitstream passthrough** for Dolby TrueHD (including Atmos), E-AC-3, AC-3, DTS and
  DTS-HD MA.
- **Gapless playback**, including gapless SACD playback to a networked amp.
- **Fast codecs of its own**, tuned for x86-64 and ARM: see [Performance](#performance).

## Disc image playback

Drop an `.iso` into a playlist and barfoo lists its tracks, with disc text, track titles and
durations.

| Disc | What barfoo reads |
|---|---|
| **SACD** | Stereo and multichannel areas, plain DSD and DST-compressed. DST is decoded by barfoo's own decoder, ported from the reference implementation. |
| **DVD-Audio** | MLP and LPCM titles from `AUDIO_TS`, including alternate mixes. |
| **DVD-Video** | Titles and chapters from `VIDEO_TS`, with AC-3, DTS, MPEG and LPCM sound. |
| **Blu-ray** | ISO images and `BDMV` folders. barfoo finds the playlists that hold the music, uses chapters as songs, and handles each audio stream (TrueHD, DTS-HD MA, LPCM and more). |

barfoo itself reads only unencrypted discs, so DVDs with CSS or CPPM are refused. For Blu-rays with AACS copy protection, libbluray uses
[libaacs](https://www.videolan.org/developers/libaacs.html) if it is installed (on Windows, `libaacs.dll`
beside `barfoo.exe`). barfoo doesn't include libaacs or any keys: libaacs needs a `KEYDB.cfg` of
your own, and whether using it is legal depends on where you live. When a disc can't be read,
barfoo says why.

Discs often hold more than one version of the same programme, such as stereo and 5.1 mixes, or
MLP and PCM. **Settings > ISO Track Loading** lets you rank formats (for example
`DSD / 1bit / 2.82MHz / 5.1` above `MLP / 24bit / 96kHz / 5.1`). barfoo then adds the best multichannel version
of each disc, and the best stereo version too if you want it.

By default PCM of 192 kHz or more comes first, then 24-bit and DSD above 16-bit, with lossy formats last.

When you add a disc with more than one version, barfoo asks which to add, with those already ticked.
**Ask which versions to add** in the same tab turns the question off.

Tags and ReplayGain for disc images are kept in an XML file next to the ISO, so the image itself
is never modified.

## DLNA streaming to networked amplifiers

**Settings > Outputs > Search network** finds the DLNA devices on your network. Each one is
then listed as an output of its own, and is remembered; until one has been found, no DLNA output is
shown. barfoo finds them over SSDP. It controls playback over UPnP
AVTransport, and the amp's own volume and mute over RenderingControl. It serves each track in the
most faithful form the renderer accepts:

- **Native DSD, including multichannel.** SACD ISO tracks, DST-compressed DFF files and DSD64 in
  WavPack go to the amp as **native DSD**. barfoo unpacks DST back to the original DSD bits and packages the result
  as DSF on the fly. Nothing is converted to PCM. **Multichannel DSD streaming over DLNA works**:
  5.1 SACD programmes play in full surround on the amp. 3.0, 4.0 and 5.0 material is padded to 5.1
  with silent channels, as renderers take only stereo or 5.1 DSD.
- **Original files, bit for bit.** FLAC, WAV, AIFF, ALAC, MP3 and other formats the renderer
  supports are served unchanged.
- **Lossless PCM for everything else.** DVD-Audio MLP, Blu-ray TrueHD and DTS-HD MA, and other
  formats the renderer can't take directly are decoded losslessly and streamed as WAV, at the
  source's own sample rate, bit depth and channel count, up to 24 bits, 192 kHz and what the
  renderer plays.
- **Gapless**, including across SACD tracks.

### Teaching barfoo what your amp plays

Renderers differ in what they support, so barfoo can find out by trying. **Test formats…**
beside a device in Settings (or `barfoo profile`) lists every format in your playlists (or your
library folders, if the playlists are empty), then plays part of a random track in each on the
renderer. Where a format doesn't play, it tries WAV versions, losing as little as possible,
until one does. The result is kept for that renderer, and barfoo uses it from then on.

Some renderers accept a format but play silence, or use the wrong speakers, and don't report
it. So barfoo asks what you hear for each format that seems to play. You can answer on the PC
or in the Android app (**⋮ > Test formats…**; in Player mode, **⋮ > Settings…**), which can also start the test. The quick test
tries only the best version of each format, and takes it that lower rates and depths play too;
it leaves out anything beyond 7.1. A format that is refused, silent or wrong is checked with a
second track before barfoo gives up on it. `barfoo profile auto` skips the questions and takes
the renderer's word. A renderer that hasn't been tested gets fixed rules that suit the Sony
TA-AN1000.

barfoo is developed and tested against a Sony TA-AN1000 integrated amplifier.

## Outputs on the computer itself

This is how it is on Linux. [Windows](#windows) and [macOS](#macos) have an exclusive output and the system's mixer too.

- **HDMI** opens the ALSA device directly, for barfoo alone, with no resampling, mixing or
  software volume. Unless you choose a device it picks the HDMI output whose ELD advertises the most capability.
- **Settings > Resampling** lets you choose a target PCM sample rate for local playback.
  Keep **Leave audio below the target sample rate unchanged** ticked, or clear it to upsample lower rates.
  For example, a 96 kHz target always reduces 192 kHz to 96 kHz. With the box ticked,
  44.1 kHz stays at 44.1 kHz. Choose Original sample rate to disable the target.
  SoX precision (16, 20, 24, 28 or 32 bits) applies to local PCM and DSD resampling.
  The DSD tab controls the DSD output rate. Changes take effect when a track opens.
- **Dolby Atmos without a receiver.** barfoo can render the Atmos objects in TrueHD itself, for
  headphones, stereo, 5.1, 7.1 or layouts with two or four height speakers up to 7.1.4, on every
  output and when converting. It is barfoo's own renderer, not Dolby's. Off by default: Settings >
  Outputs.
- **Bitstream passthrough.** Dolby TrueHD and Atmos, E-AC-3, AC-3, DTS and DTS-HD go to the
  receiver as IEC 61937 bitstreams whenever the sink supports them. Otherwise they're decoded
  to PCM.
- **DSD to PCM** at 176.4 kHz (or 192 kHz for the 48 kHz family), with no added gain, so it
  never clips. **Settings > DSD** has other rates for this computer's outputs. The converter goes straight to the output's sample rate, resampling only once.
- **System** goes through PipeWire, for when you want the desktop's own sink and volume, with
  ReplayGain applied on playback. It is the output until you choose another, which barfoo then remembers.

## Library and tagging

- Opens `.m3u` and `.m3u8` playlist files: the files they name are added in their order.
- Opens foobar2000's `.fpl` playlists in the same way, with the single tracks they name on SACD images and in cue sheets. Tracks
  on other discs are found by their length and format. barfoo doesn't write this format.
- Opens the tag `.xml` beside a disc image too: drop it in, and the disc is added with its tags.
- Playlists stored in SQLite. **Reload info from file(s)** reads changed files again in the background.
- **Refresh playlist** reads every file of a playlist again and removes entries whose files are gone. Those on a drive
  that may only be disconnected stay.
- **Clear playlist on close**, in the right-click menu of a playlist's tab, empties that playlist when barfoo closes. Settings > Library
  has one for all playlists.
- foobar2000-style columns: choose them, move them, and sort by clicking a header. An album art
  column and title-formatting strings are included.
- Search, shuffle playback, and resume where you left off.
- Tag editing for every common format, where everything you don't change stays as it is, byte for byte. Tags for
  DTS, WAV and other files that can't carry them are kept in a sidecar file.
- **Album tagging from MusicBrainz, Discogs or an XML file.** It fetches the front cover for folders that
  don't have one. With an XML file it can name the files after their tags too. Discogs needs a personal access token.
- **ReplayGain 2.0 scanning** (ITU-R BS.1770, gated album gain).

## Utilities

- **Converter** to FLAC, WavPack (also hybrid, with or without a correction file, and DSD as it is), MP3, AAC or MKA (FLAC in Matroska, or the source's own
  compressed track copied as it is, with Dolby Atmos and DTS:X), with optional remixing, resampling and bit-depth
  reduction. **SoX precision** below **Sample rate** is remembered separately from playback.
  It affects rate changes, including DSD to PCM. Audio you don't change stays bit-exact. Processing is done in 64-bit float, with
  TPDF dither. Uses as many threads as it measures to be fastest, or as many as you set, and
  shows its speed, the time left and when it will be done.
- **MP3 stream repair** removes junk and damaged frames, rebuilds the Xing/LAME header and seek
  table, and keeps tags byte for byte.
- **Verification**: `barfoo verify` decodes FLAC, WavPack and TAK files and compares them with their stored MD5s.
- **Decode problem log**: damaged frames found during playback are logged next to the playlist
  database, and shown in **Settings > Decode Problem Log**, where a click on a folder opens it. If barfoo has to close unexpectedly, `crash.log` in the same
  place says what it was doing.

## Remote control

barfoo advertises a JSON-over-HTTP remote control API on the local network over mDNS
(`_barfoo._tcp`). The companion **Android app** in [`android/`](android/) browses the library,
searches, manages the playlist and controls playback, including the amp's volume.

### Play on your phone

The app can also make **the phone itself** the output: tap the output button, choose
**This phone…** from the list, then pick a quality:

- **Low**: MP3 (LAME VBR V4, about 165 kbps), light on mobile data.
- **High**: the original file when the phone can play it and it's CD quality or less (16-bit
  FLAC, MP3, AAC, Ogg Vorbis, 16-bit WAV); anything better, such as hi-res, multichannel,
  DSD and disc images, is sent as 16-bit stereo FLAC at 44.1 or 48 kHz.

Choosing it mid-track carries on from the same place. Playback continues with the screen off,
and the notification has Pause, Next and Stop. barfoo still runs the playlist: the phone
plays what it's given and reports back, and the window and app show its progress. Low quality
needs an FFmpeg built with LAME (`libmp3lame`) where barfoo runs, as distributions' are.

barfoo can also run as a **headless daemon** (`barfoo daemon`), with no window, controlled
entirely from the app.

### Player mode

The first time, the app opens on a choice of **Remote Control** or **Player**. In Player mode barfoo itself
runs on the phone or tablet: it plays music from SMB and NFS shares and from the device's own
storage, on the device or on a DLNA renderer. **⋮ > Settings…** holds the music sources, the
DLNA devices, Dolby Atmos, DSD Threaded Playback and ISO Track Loading. Converting and tag writing aren't available there.

Player mode has the outputs of the PC version: **System**, **HDMI** and your DLNA devices, with ReplayGain on the System
output. Over HDMI it plays up to 7.1.4 channels at their own rate, past Android's mixer where the device allows, and sends
Dolby TrueHD, E-AC-3, AC-3, DTS and DTS-HD untouched to an amp that takes them. How much of that works is up to the
device: what Android refuses is decoded, or mixed down to the speakers there are, and the line under the track says how
it is being played.

### On a television

On a TV or a TV box the app has a screen like the PC's, made for a remote: playlists as tabs, tracks in columns, and what
plays below. Up and down move along the tracks, left and right change the playlist, OK plays or pauses, and holding OK (or
the menu button) opens a menu with everything else. Back returns to the playing track. Search, adding music and the settings work
with the remote too. In Player mode the remote's play,
pause and skip buttons work with the app in the background too. **TV interface** and **Phone interface** in the menus
switch by hand.

## Performance

barfoo's lossless codecs are its own, in Rust with vector code and assembly for the processors it runs on. What a
processor can do is found out at run time, so one program suits all of its kind, and everything has a portable
version beside it. The codecs give the same samples either way; the resampler and Atmos may differ by rounding.

How many times as fast they are, on one thread:

**Decoding, against FFmpeg 9.1 with its own assembly**

| | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|
| FLAC decoding | 3.0 | 2.8 | 2.2 | 2.4 | 2.2 | 2.2 | 2.4 | 3.1 | 1.6 | 2.5 |
| WavPack decoding | 3.0 | 3.1 | 2.6 | 2.0 | 2.0 | 2.1 | 2.2 | 2.3 | 2.0 | 2.6 |
| DST decoding | 6.5 | 5.4 | 4.5 | 2.9 | 3.1 | 3.1 | 3.3 | 3.0 | 2.9 | 4.0 |
| MLP decoding | 3.6 | 3.5 | 3.4 | 4.6 | 4.4 | 4.5 | 3.0 | 4.0 | 2.5 | 2.0 |
| TrueHD decoding | 3.7 | 3.5 | 3.5 | 4.6 | 4.4 | 4.5 | 3.2 | 4.4 | 2.7 | 2.0 |
| DTS-HD Master Audio decoding | 3.9 | 3.3 | 2.4 | 3.0 | 2.5 | 2.3 | 1.9 | 1.9 | 2.1 | 1.7 |

**Encoding, WavPack with a correction file, and Dolby Atmos, against barfoo's first version of each**

| | Zen 4 | Zen 2 | Broadwell | X3 | A715 | A76 | A510 | A55 | A76, 32-bit | A55, 32-bit |
|---|---|---|---|---|---|---|---|---|---|---|
| FLAC encoding | 1.4 | 1.3 | 1.3 | 1.5 | 1.6 | 1.5 | 1.4 | 1.3 | 1.0 | 1.0 |
| WavPack encoding | 1.6 | 1.6 | 1.2 | 1.4 | 1.4 | 1.4 | 1.7 | 1.9 | 1.0 | 1.0 |
| Hybrid WavPack encoding | 2.3 | 2.4 | 1.9 | 1.8 | 1.8 | 2.0 | 1.9 | 2.1 | 1.0 | 1.0 |
| DSD in WavPack, encoding | 1.7 | 1.8 | 1.7 | 1.4 | 1.4 | 1.4 | 1.3 | 1.5 | 0.9 | 0.9 |
| Hybrid WavPack with its .wvc, decoding | 1.7 | 1.8 | 1.5 | 1.4 | 1.5 | 1.5 | 1.7 | 1.7 | 1.6 | 1.9 |
| Dolby Atmos, decoding and rendering | 3.8 | 3.6 | 3.3 | 2.5 | 2.5 | 3.1 | 3.4 | 3.4 | 5.8 | 5.6 |

Each figure is the geometric mean over the formats measured, with up to 10 seconds from real tracks of up to five albums for each.
Zen 4 is a Ryzen 7 7800X3D, Zen 2 an Epyc 7K62, Broadwell a Xeon E5-2696 v4 with Windows. X3, A715 and A510 are the cores of a
Tensor G3 phone, A76 and A55 those of a Snapdragon 860 tablet. On 32-bit ARM the encoders are mostly the portable code, and
some hybrid WavPack and DSD encoding is slower than the first version. [CLAUDE.md](CLAUDE.md#speed) has every format, and
[speeds.tsv](tools/bench/speeds.tsv) the range and the multiples of real time.

### What runs on which processor

| Processor | Code |
|---|---|
| x86-64 with AVX2 | Vector code and assembly for every lossless codec, Atmos, the resampler, DSD to PCM and ReplayGain scanning |
| x86-64 with AVX-512 | Also wider code for parts of FLAC, WavPack encoding, DSD in WavPack, DST, MLP, TrueHD and DTS-HD |
| Intel's x86-64 | Loops of their own for FLAC, WavPack, MLP and TrueHD, as some instructions are slow there |
| 64-bit ARM | NEON and assembly for FLAC, WavPack, DST, MLP, TrueHD, Atmos and DTS-HD; SVE for 24-bit FLAC encoding. On Linux and Android some loops are ordered for the kind of core: A55, A510, A715, X3, or others as the A76 |
| 32-bit ARM with NEON | Vector code and assembly for decoding the same formats |
| Any other | The portable code |

ALAC, TTA, Monkey's Audio, TAK, WMA Lossless, the resampler, DSD to PCM and ReplayGain scanning have vector code for AVX2 only. On ARM they run the portable code.

The codecs are the same on every system. What differs is the sound output and the processors that there are builds for:

| System | Processors | Outputs on the device itself | Dolby and DTS bitstreams |
|---|---|---|---|
| Linux | x86-64, 64-bit ARM | HDMI (ALSA, exclusive), System (PipeWire) | Yes |
| Windows | x86-64 | Exclusive (WASAPI), System | Yes |
| macOS | Apple silicon, Intel | Exclusive (Core Audio), System | No |
| Android | 64-bit ARM, 32-bit ARM with NEON | HDMI, System | Where the device allows it |

Playback decodes ahead, and shares the heavy work of DSD (unpacking DST and WavPack's DSD, and making PCM of it) out over up to four
threads. The converter runs a track on each thread.

`barfoo bench` times every codec on your own processor. `barfoo bench --plain` shows the portable code beside them.

## Building

### Linux

barfoo needs Rust and the development packages for FFmpeg (9.1 or later), ALSA, GTK 4, libbluray (1.5 or later) and SQLite.
Of FFmpeg only libavcodec and libavutil are used.

```bash
cargo build --release
```

To share the binary, build it with `./build.sh` instead: it leaves out the path of your home
folder, which Rust otherwise puts into the program. `./package.sh` does that and packs the result
into `dist/barfoo-linux-<processor>.tar.xz` (`./package.sh app.apk` adds the Android app). It runs only
on systems with the same major versions of FFmpeg and the other libraries.

To build a daemon-only binary that doesn't need GTK:

```bash
cargo build --release --no-default-features
```

### Codecs

barfoo has its own lossless codecs: FLAC and WavPack (PCM
and DSD) both ways, and decoders for floating-point WavPack, ALAC, TTA, Monkey's Audio, TAK, WMA Lossless, DST, MLP,
TrueHD with Atmos, and DTS-HD Master Audio. It also takes every kind of file and disc apart itself, reads and writes
their tags, and makes the MP3 and M4A files. Its DSD filter produces one PCM sample per byte. Sample rates are changed by
a port of libsoxr. The default 28-bit Very High Quality setting controls filter precision independently of the output
bit depth.

[FFmpeg's libavcodec](FFMPEG.md) decodes the lossy formats and encodes MP3 and AAC. The `ffmpeg` program is only used by
tests and benchmarks, to make files and to compare with what it decodes. Online lookups use `curl`.

### Windows

For 64-bit Windows 10 and 11. It needs Rust (MSVC), Visual Studio's C++ and Clang components, and [vcpkg](https://vcpkg.io)
with `VCPKG_ROOT` set. In PowerShell:

```powershell
windows\setup-deps.ps1   # once, and slow: builds FFmpeg, libbluray and GTK into barfoo\ in the vcpkg folder, and an ffmpeg for the tests (-NoTests: without)
windows\build.ps1        # target\release\barfoo.exe, with everything it needs beside it
windows\package.ps1      # packs it all into dist\barfoo-<version>-windows-x64.7z (-Apk adds the Android app)
```

`windows\build-native.ps1` builds for your own processor instead, into `target\native\release`. That program
may not start on another PC, so don't share it.

Add `-DaemonOnly` to the setup and build scripts for the build without a window. Online lookups need `curl` beside
`barfoo.exe` or on the `PATH`.

Two outputs play on the PC itself:

- **Exclusive (bit-perfect)** takes over the device (WASAPI exclusive mode), bypassing the
  Windows mixer, and sends Dolby and DTS as bitstreams when the device accepts them. Lossy
  formats, decoded to 32 bits, are cut to 24 when that is all the device takes.
- **System (Windows)** goes through the Windows mixer, along with other programs' sound.

### macOS

For macOS 11 or later, on Apple silicon and Intel. It needs Rust, Xcode's command line tools and Python 3:

```bash
mac/setup-deps.sh   # once: GTK and others from conda-forge, and builds FFmpeg and libbluray, in /opt/barfoo-deps (BARFOO_DEPS)
mac/build.sh        # dist/mac/barfoo.app, with everything it needs inside; "mac/build.sh test" runs the tests
mac/package.sh <Apple silicon's barfoo.app> <Intel's barfoo.app>   # one .dmg for both
```

`BARFOO_ARCH=arm64` or `x86_64`, for both `setup-deps.sh` and `build.sh`, builds for the other kind of Mac. Without a Mac,
GitHub builds the `.dmg`: **Actions > Mac > Run workflow**. The app isn't signed by a registered developer, so macOS asks
before it opens for the first time.

The outputs are **Exclusive (bit-perfect)**, which takes over the device and sets it to the music's own sample rate, exact up to
24 bits and without bitstreams, and **System (macOS)**, through its mixer.

### Android

For Android 8 or later. It needs the Android SDK and NDK, and Rust from rustup with the Android targets:

```bash
android/native/build-deps.sh arm64-v8a     # once; armeabi-v7a for 32-bit devices, x86_64 for the emulator
android/native/build-engine.sh arm64-v8a   # the engine for Player mode
(cd android && gradle assembleRelease)
android/native/sign-release.sh
```

[`build-deps.sh`](android/native/build-deps.sh) says which sources it expects.

## Configuration

Right-click a playlist and open **Settings…**:

- **Library** sets the folders the remote app may browse, and can empty all playlists when barfoo closes.
- **ISO Track Loading** chooses which versions of a disc are added to a playlist.
- **Outputs** sets the HDMI or exclusive output device (automatic by default on Linux), and finds the DLNA devices to
  offer as outputs (**Search network**). **Rename…** changes what barfoo calls a device, and **Test
  formats…** finds out what it plays. **Dolby Atmos** is chosen here too.
- **Resampling** sets the target sample rate and the precision for local playback.
- **DSD** sets the sample rate that DSD becomes PCM at, and whether its work is shared out over several cores.
- **Decode Problem Log** shows the damaged frames found during playback.

Settings are kept in `~/.config/barfoo/config` (`%APPDATA%\barfoo\config` on Windows, `~/Library/Application Support/barfoo/config` on macOS). For scripts and the headless daemon, the
environment variables `BARFOO_LIBRARY` (folders separated by `:`, or `;` on Windows), `BARFOO_DEVICE`,
`BARFOO_RENDERER` (the device's own name, not one given with **Rename…**) and `BARFOO_ATMOS` (a layout,
such as `headphones` or `5.1.4`) and `BARFOO_THREADED` (`off` keeps DSD playback on one thread) override them. `BARFOO_OUTPUT` chooses the output: `hdmi`, `pipewire` (System) or `dlna`, which is the daemon's usual one.

A few fixed choices live in [`src/config.rs`](src/config.rs): change them and rebuild. They
include passthrough on or off, the DLNA and remote-control ports, the maximum DLNA sample rate,
native DSD over DLNA, and the usual DSD-to-PCM rate.

Playlists and logs are stored in `$XDG_DATA_HOME/barfoo` (normally `~/.local/share/barfoo`,
`%LOCALAPPDATA%\barfoo` on Windows, or `~/Library/Application Support/barfoo` on macOS).

## Credits

barfoo's SACD support stands on earlier open work:

- **DST decoder.** [`src/dst.rs`](src/dst.rs) is a Rust port of **libdstdec**, the DST
  (Direct Stream Transfer) decoder derived from the reference decoder of ISO/IEC 14496-3
  (MPEG-4 Audio, Subpart 10, lossless coding of oversampled audio), as distributed with
  [sacd-ripper](https://github.com/sacd-ripper/sacd-ripper) and Maxim V. Anisiutkin's
  foo_input_sacd. The vectorised prediction and the assembly version are barfoo's own; the bit
  stream handling, filter and probability tables follow libdstdec, whose notice is in
  [`COPYING.DST`](COPYING.DST).
- **SACD disc layout.** The reading of the master TOC, area TOCs, disc text and audio
  sectors in [`src/sacd.rs`](src/sacd.rs) follows sacd-ripper and foo_input_sacd.
- **SACD metabase.** Tags for disc images are kept in the XML "SACD metabase" format of
  foo_input_sacd, so files written by either program open in the other.

The FLAC decoder and encoder ([`src/flac`](src/flac/mod.rs)) are a port of
[libFLAC](https://github.com/xiph/flac) 1.5, under its BSD-style licence
([`COPYING.Xiph`](COPYING.Xiph)). The WavPack codec ([`src/wavpack`](src/wavpack/mod.rs)) is a port of
[WavPack](https://www.wavpack.com) 5.9.0 ([`COPYING.WavPack`](COPYING.WavPack)).

The MLP and TrueHD decoder ([`src/mlp`](src/mlp/mod.rs)) is a port of the Rust crate
[truehd](https://github.com/truehdd/truehdd) by Rainbaby, under the Apache License 2.0
([`COPYING.truehd`](COPYING.truehd)). Its reading of Atmos metadata comes from
the crate [oamd](https://github.com/truehdd/oamd) by the same author, under the same licence.

The DTS-HD Master Audio decoder ([`src/dts`](src/dts/mod.rs)) is a port of the one in the Rust
crates [karbon-audio](https://crates.io/crates/karbon-audio) and karbon-audio-lgpl by LaRevueGeeK,
which follows FFmpeg's by foo86. The [DSD filter](src/dsdpcm/filter.rs) uses coefficients from
FFmpeg's dsd2pcm, based on Sebastian Gesemann's work. The decoders for [Monkey's Audio](src/ape.rs), [TAK](src/tak.rs)
and [WMA Lossless](src/wmal.rs) follow FFmpeg's, by Benjamin Zores, by Paul B Mahol, and by Sascha Sommer, Andreas Öman,
Mashiat Sarker Shakkhar and others, as do the readers of [Monkey's Audio](src/demux/ape.rs) and [TAK files](src/demux/tak.rs) and the [writer of HDMI bursts](src/spdif/burst.rs). All of these are under the GNU
LGPL 2.1 or later ([`COPYING.DTS`](COPYING.DTS)).

The ALAC decoder ([`src/alac.rs`](src/alac.rs)) follows Apple's reference decoder, under the Apache License 2.0
([`COPYING.alac`](COPYING.alac)).

The resampler ([`src/soxr`](src/soxr.rs)) is a port of the [SoX Resampler Library](https://sourceforge.net/projects/soxr/)
by Rob Sykes, with fast Fourier transforms of its own. It is under the GNU LGPL 2.1 or later, too
([`COPYING.soxr`](COPYING.soxr)).

Thanks also to [FFmpeg](https://ffmpeg.org), which decodes the lossy formats and encodes AAC, LAME, which encodes MP3,
[libbluray](https://www.videolan.org/developers/libbluray.html),
[MusicBrainz](https://musicbrainz.org), [Discogs](https://www.discogs.com) and the [Cover Art Archive](https://coverartarchive.org),
and to foobar2000 and DeaDBeeF, whose design barfoo follows.
