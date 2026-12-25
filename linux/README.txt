barfoo: a bit-perfect audio player
==================================

There is nothing to install: unpack the folder somewhere and start barfoo in it. The first
start adds barfoo to the desktop's menu, pointing at that place; start it again by hand if you
move the folder.

It uses the system's own libraries, so it only runs where they match the ones it was built with:
@NEEDS@
Arch Linux, CachyOS and other up-to-date Arch relatives have them in these packages:
  ffmpeg gtk4 libbluray alsa-lib sqlite
To see what is missing (no output is good):
  ldd ./barfoo | grep 'not found'
On another distribution, or after a major FFmpeg update, build barfoo from its source instead.

- Right-click the playlist for everything: adding files and folders, and Settings.
- The box at the top left picks the output. "System" goes through PipeWire. "HDMI" sends the
  music to the device untouched, and no other program can use that device meanwhile.
- For network amps and TVs: Settings > Outputs > Search network.
- With a firewall, let in TCP ports 8973 (music for network amps) and 8974 (the phone app), and
  UDP port 5353 (so that the app finds barfoo).

Some tag operations and cover downloads use ffmpeg and curl when installed. Making MP3 needs an
FFmpeg built with LAME, as distributions' are.

barfoo's FLAC decoder and encoder are ported from libFLAC, whose licence is in COPYING.Xiph.
The lossless integer PCM and DSD codec is based on WavPack 5.9.0, licensed under COPYING.WavPack.
The MLP and TrueHD decoder is ported from the Rust crates truehd and oamd, licensed under COPYING.truehd.
The DTS-HD Master Audio decoder follows FFmpeg's and is under the GNU LGPL 2.1 or later: COPYING.DTS
says where its source is.

Phone app
---------
If there is a barfoo-remote.apk here, it is the Android app (Android 8 or later). Copy it to
the phone and open it; Android asks to allow installing from that source. It finds barfoo by
itself while barfoo is running on the same network.

Anyone on the same network can control barfoo with the app, so use it on networks you trust.

To remove barfoo, delete this folder, ~/.local/share/barfoo (playlists), ~/.config/barfoo
(settings), ~/.local/share/applications/org.barfoo.Player.desktop and
~/.local/share/icons/hicolor/scalable/apps/org.barfoo.Player.svg.
