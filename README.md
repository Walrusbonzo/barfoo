<p align="center"><img src="assets/barfoo.svg" width="96" alt="barfoo"></p>

# barfoo

**A simple but powerful Rust-based Linux audio player.**

barfoo is a bit-perfect music player in the spirit of foobar2000 and DeaDBeeF: a fast
playlist-centred window, a single self-contained executable, and no plugin system or settings
maze. Your audio reaches the DAC or amplifier unchanged: barfoo doesn't resample, mix or apply
volume unless you ask it to.

## Highlights

- **Comprehensive playback support**: FLAC, WAV, AIFF, ALAC, APE, WavPack, TTA, TAK, MP3,
  AAC, Ogg Vorbis, Opus, Musepack, WMA, DSF/DFF (including DST), AC-3, E-AC-3, DTS, DTS-HD,
  TrueHD/MLP, Matroska audio and cue sheets.
- **Disc image playback**: SACD, DVD-Audio and Blu-ray ISO images play directly, with no
  ripping or extraction step.
- **Bitstreaming over DLNA to networked amps**: barfoo streams to DLNA/UPnP renderers on your
  network, including **native multichannel DSD**.
- **HDMI bitstream passthrough** for Dolby TrueHD (including Atmos), E-AC-3, AC-3, DTS and
  DTS-HD MA.
- **Gapless playback**, including gapless SACD playback to a networked amp.

## SACD, DVD-Audio and Blu-ray ISO playback

Drop an `.iso` into a playlist and barfoo lists its tracks, with disc text, track titles and
durations.

| Disc | What barfoo reads |
|---|---|
| **SACD** | Stereo and multichannel areas, plain DSD and DST-compressed. DST is decoded by barfoo's own decoder, ported from the reference implementation. |
| **DVD-Audio** | MLP and LPCM titles from `AUDIO_TS`, including alternate mixes. |
| **Blu-ray** | ISO images and `BDMV` folders. barfoo finds the playlists that hold the music, uses chapters as songs, and handles each audio stream (TrueHD, DTS-HD MA, LPCM and more). |

Discs often hold more than one version of the same programme, such as stereo and 5.1 mixes, or
MLP and PCM. **ISO Track Loading** lets you rank formats (for example
`DSD / 5.1` above `MLP / 24bit / 96kHz / 5.1`). barfoo then adds the best multichannel version
of each disc, and the best stereo version too if you want it.

Tags and ReplayGain for disc images are kept in an XML file next to the ISO, so the image itself
is never modified.

## DLNA streaming to networked amplifiers

barfoo finds DLNA renderers on the local network over SSDP. It controls playback over UPnP
AVTransport, and the amp's own volume and mute over RenderingControl. It serves each track in the
most faithful form the renderer accepts:

- **Native DSD, including multichannel.** SACD ISO tracks and DST-compressed DFF files go to the
  amp as **native DSD**. barfoo unpacks DST back to the original DSD bits and packages the result
  as DSF on the fly. Nothing is converted to PCM. **Multichannel DSD streaming over DLNA works**:
  5.1 SACD programmes play in full surround on the amp. 5.0 material is padded with a silent LFE
  channel for renderers that only accept 5.1 DSD.
- **Original files, bit for bit.** FLAC, WAV, AIFF, ALAC, MP3 and other formats the renderer
  supports are served unchanged.
- **Lossless PCM for everything else.** DVD-Audio MLP, Blu-ray TrueHD and DTS-HD MA, and other
  formats the renderer can't take directly are decoded losslessly and streamed as WAV, at the
  source's own sample rate, bit depth and channel count.
- **Gapless**, including across SACD tracks.

barfoo is developed and tested against a Sony TA-AN1000 integrated amplifier.

## HDMI output

- **Exclusive ALSA output.** barfoo opens the device directly, with no resampling, mixing or
  software volume. It picks the HDMI output whose ELD advertises the most capability.
- **Bitstream passthrough.** Dolby TrueHD and Atmos, E-AC-3, AC-3, DTS and DTS-HD go to the
  receiver as IEC 61937 bitstreams whenever the sink supports them. Otherwise they're decoded
  to PCM.
- **DSD to PCM** at 176.4 kHz (or 192 kHz for the 48 kHz family), with no added gain, so it
  never clips.
- **System output** through PipeWire, for when you want the desktop's own sink and volume, with
  ReplayGain applied on playback.

## Library and tagging

- Playlists stored in SQLite, with fast background refresh of changed files.
- foobar2000-style columns: choose them, move them, and sort by clicking a header. An album art
  column and title-formatting strings are included.
- Search, shuffle playback, and resume where you left off.
- Tag editing for every common format, with MP3 tags written as ID3v2.4. Tags for DTS, WAV and
  other files that can't carry them are kept in a sidecar file.
- **MusicBrainz album tagging**, which also fetches the front cover from the Cover Art Archive
  for folders that don't have one.
- **ReplayGain 2.0 scanning** (ITU-R BS.1770, gated album gain).

## Utilities

- **Converter** to FLAC, WavPack, MP3 or AAC, with optional remixing, resampling and bit-depth
  reduction. Audio you don't change stays bit-exact. Processing is done in 64-bit float, with
  TPDF dither.
- **MP3 stream repair** removes junk and damaged frames, rebuilds the Xing/LAME header and seek
  table, and keeps tags byte for byte.
- **Decode problem log**: damaged frames found during playback are logged next to the playlist
  database.

## Remote control

barfoo advertises a JSON-over-HTTP remote control API on the local network over mDNS
(`_barfoo._tcp`). The companion **Android app** in [`android/`](android/) browses the library,
searches, manages the playlist and controls playback, including the amp's volume.

barfoo can also run as a **headless daemon** (`barfoo daemon`), with no window, controlled
entirely from the app.

## Building

barfoo needs Rust and the development packages for FFmpeg, ALSA, GTK 4 and libbluray.

```bash
cargo build --release
```

To build a daemon-only binary that doesn't need GTK:

```bash
cargo build --release --no-default-features
```

The converter and some utilities call command-line tools when they're used: `flac`, `wavpack`,
`lame`, `ffmpeg`, `metaflac` and `curl`.

## Configuration

barfoo has no settings dialog. Its few fixed choices live in [`src/config.rs`](src/config.rs):
change them and rebuild. They include the ALSA device, passthrough on or off, the DLNA renderer
name and port, the maximum DLNA sample rate, native DSD over DLNA, and the folders the remote
app may browse. Two environment variables override settings at runtime:

- `BARFOO_DEVICE` sets the ALSA device.
- `BARFOO_LIBRARY` sets the library folders, as a colon-separated list.

Playlists and logs are stored in `$XDG_DATA_HOME/barfoo` (normally `~/.local/share/barfoo`).
