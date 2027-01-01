barfoo: a bit-perfect audio player
==================================

For Macs with Apple silicon and with Intel processors.

To install: drag barfoo onto the Applications folder beside it.

The first time: macOS stops barfoo, because it isn't signed by a developer registered with Apple.
- Open barfoo once, and close the message (choose Done, not Move to Trash).
- Open System Settings > Privacy & Security, scroll down to the message about barfoo, and click
  Open Anyway. On macOS 14 and older, right-click barfoo and choose Open instead.
After that it opens as any other app.

- macOS asks whether barfoo may find devices on the local network: the phone app and network (DLNA)
  amps and TVs need that. It may also ask before barfoo reads some folders.
- Right-click the playlist for everything: adding files and folders, and Settings.
- The box at the top left picks the output. "System" goes through the macOS mixer. "Exclusive" takes
  the device over and sets it to the music's own sample rate; no other program can use it meanwhile.
  It is exact up to 24 bits. Dolby and DTS are decoded, not sent on to a receiver.
- For network amps and TVs: Settings > Outputs > Search network.

To remove barfoo, delete it from Applications, and barfoo in ~/Library/Application Support (playlists
and settings).

The licences of all parts are inside the app: right-click it, Show Package Contents, then
Contents/Resources/licenses. FFmpeg and the other libraries are separate files in Contents/Frameworks.
