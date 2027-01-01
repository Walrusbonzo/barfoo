#!/bin/bash
# One installer for both kinds of Mac, of the apps built on each:
#   mac/package.sh <Apple silicon's barfoo.app> <Intel's barfoo.app>
set -euo pipefail
cd "$(dirname "$0")/.."
arm=$1 intel=$2
out=dist/mac/image
rm -rf "$out"
mkdir -p "$out"
cp -R "$arm" "$out/barfoo.app"
app=$out/barfoo.app
both() { (cd "$1/Contents" && find MacOS Frameworks -type f | sort); }
diff <(both "$arm") <(both "$intel") || { echo "package.sh: the two apps have other libraries" >&2; exit 1; }
both "$arm" | while read -r f; do
    lipo -create "$arm/Contents/$f" "$intel/Contents/$f" -output "$app/Contents/$f"
done
# The later of both.
minimum() { /usr/libexec/PlistBuddy -c "Print LSMinimumSystemVersion" "$1/Contents/Info.plist"; }
/usr/libexec/PlistBuddy -c "Set LSMinimumSystemVersion $(printf '%s\n' "$(minimum "$arm")" "$(minimum "$intel")" | sort -V | tail -1)" "$app/Contents/Info.plist"
codesign --force --deep --sign - "$app"
codesign --verify --deep --strict "$app"
ln -s /Applications "$out/Applications"
cp mac/README.txt "$out/Read me first.txt"
# What was built here. (GTK names the folder of the server that conda-forge built it on.)
c=$app/Contents
./check-personal.sh "$c/MacOS" "$c/Resources" "$c/Info.plist" "$c"/Frameworks/libav* "$c"/Frameworks/libbluray* "$out/Read me first.txt"
version=$(/usr/libexec/PlistBuddy -c "Print CFBundleShortVersionString" "$app/Contents/Info.plist")
dmg=dist/mac/barfoo-$version-mac.dmg
rm -f "$dmg"
hdiutil create -quiet -volname "barfoo $version" -srcfolder "$out" -fs HFS+ -format UDZO "$dmg"
echo "Packed $dmg ($(du -h "$dmg" | cut -f1))"
