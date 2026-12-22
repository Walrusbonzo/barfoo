#!/bin/sh
# Signs the release APK (gradle assembleRelease, in android/) with barfoo's release key and
# puts it in dist/barfoo-<version>.apk. Stops if the APK holds the path of a home folder.
#
#   android/native/sign-release.sh
#
# apksigner asks for the key's password; it is never stored or shown. To sign without being
# asked, put the password in a file only you can read and give its path:
#   BARFOO_KS_PASS_FILE=~/.android/barfoo-release.pass android/native/sign-release.sh
# The key is ~/.android/barfoo-release.p12 unless BARFOO_KEYSTORE names another.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
BT=$(ls -d "$HOME"/Android/build-tools/* | sort -V | tail -1)
KS=${BARFOO_KEYSTORE:-$HOME/.android/barfoo-release.p12}
IN=$REPO/android/app/build/outputs/apk/release/app-release-unsigned.apk
VERSION=$(sed -n 's/.*versionName = "\(.*\)".*/\1/p' "$REPO/android/app/build.gradle.kts")
OUT=$REPO/dist/barfoo-$VERSION.apk

[ -f "$IN" ] || { echo "No release build: run gradle assembleRelease in android/ first." >&2; exit 1; }
[ -f "$KS" ] || { echo "No key at $KS" >&2; exit 1; }
"$REPO/check-personal.sh" "$IN"
mkdir -p "$REPO/dist"
ALIGNED=$(mktemp --suffix=.apk)
trap 'rm -f "$ALIGNED"' EXIT

"$BT/zipalign" -f 4 "$IN" "$ALIGNED"
if [ -n "${BARFOO_KS_PASS_FILE:-}" ]; then
    "$BT/apksigner" sign --ks "$KS" --ks-pass "file:$BARFOO_KS_PASS_FILE" --out "$OUT" "$ALIGNED"
else
    "$BT/apksigner" sign --ks "$KS" --out "$OUT" "$ALIGNED"
fi
"$BT/apksigner" verify --print-certs "$OUT" | grep -E "DN:|SHA-256"
echo "Signed: $OUT"
