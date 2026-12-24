barfoo: a bit-perfect audio player
==================================

Needs 64-bit Windows 10 or 11. There is nothing to install: unpack the whole folder
somewhere and start barfoo.exe. Keep the other files beside it.

- Windows may warn about an unknown publisher, because the program isn't signed.
- If the Windows Firewall asks, allow barfoo on private networks: the phone app and
  playing to network (DLNA) amps and TVs need it.
- Right-click the playlist for everything: adding files and folders, and Settings.
- The box at the top left picks the output. "System" goes through the Windows mixer.
  "Exclusive" sends the music to the device untouched, and no other program can use that
  device meanwhile.
- For network amps and TVs: Settings > Outputs > Search network.

The built-in WavPack codec handles lossless integer PCM. Its licence is in licenses/wavpack.txt.
The DTS-HD Master Audio decoder follows FFmpeg's and is under the GNU LGPL 2.1 or later:
licenses/dts.txt says where its source is.

Phone app
---------
If there is a barfoo-remote.apk here, it is the Android app (Android 8 or later). Copy it to
the phone and open it; Android asks to allow installing from that source. It finds barfoo by
itself while barfoo is running on the same network.

Anyone on the same network can control barfoo with the app, so use it on networks you trust.

To remove barfoo, delete this folder, %LOCALAPPDATA%\barfoo (playlists) and %APPDATA%\barfoo
(settings).

The licenses folder has the licences of the libraries included. FFmpeg and the others are
used as separate DLLs, which can be replaced with your own builds.
