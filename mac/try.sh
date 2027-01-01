#!/bin/bash
# Tries an app: decodes made-up music, and opens the window with a file as Finder does. The picture of the
# screen is window.png.
set -euo pipefail
app=$1
b=$app/Contents/MacOS/barfoo
file "$b"
codesign --verify --deep --strict "$app"
t=$(mktemp -d)
python3 - "$t" <<'P'
import math, struct, sys, wave
for name, rate, ch in (("stereo", 44100, 2), ("six", 48000, 6)):
    w = wave.open(f"{sys.argv[1]}/{name}.wav", "wb")
    w.setnchannels(ch); w.setsampwidth(2); w.setframerate(rate)
    w.writeframes(b"".join(struct.pack("<h", int(9000 * math.sin(i * (c + 1) * .05))) for i in range(rate * 20) for c in range(ch)))
P
for f in flac alac aac; do
    case $f in flac) x=flac k=flac ;; alac) x=m4a k=m4af ;; aac) x=aac k=adts ;; esac
    afconvert -f "$k" -d "$f" "$t/stereo.wav" "$t/$f.$x"
done
"$b" decode "$t"/* | tee "$t/decoded"
[ "$(grep -c ' Hz ' "$t/decoded")" = 5 ]
# Lossless ones are all the same.
[ "$(grep -E 'stereo.wav|flac.flac|alac.m4a' "$t/decoded" | cut -d' ' -f1 | sort -u | wc -l | tr -d ' ')" = 1 ]
"$b" devices || true
"$b" bench --seconds 1 flac || true
# In the window, opened as from Finder; then drawn with OpenGL.
for how in usual gl; do
    with=(--env GSK_DEBUG=renderer)
    [ $how = usual ] || with+=(--env "GSK_RENDERER=$how")
    open -a "$(cd "$app" && pwd)" "${with[@]}" --stderr "$t/said-$how" "$t/flac.flac"
    sleep 15
    echo "== drawn by $how"
    pgrep -fl MacOS/barfoo || [ $how != usual ]
    head -40 "$t/said-$how" || true
    if screencapture -x "window-$how.png"; then
        # Small, for the log too.
        sips -s format jpeg -s formatOptions 60 -Z 1100 "window-$how.png" --out window.jpg > /dev/null
        echo "picture: $(base64 -i window.jpg | tr -d '\n')"
    fi
    pkill -TERM -f MacOS/barfoo || true
    sleep 2
done
ls -la ~/Library/"Application Support"/barfoo
sqlite3 ~/Library/"Application Support"/barfoo/barfoo.db "select count(*) from tracks" || true
cat ~/Library/"Application Support"/barfoo/crash.log 2>/dev/null && exit 1 || true
