#!/bin/sh
# Builds barfoo and packs it into dist/barfoo-linux-<arch>.tar.xz, to give away. It still needs
# the libraries it was built with, which the README inside lists. "./package.sh app.apk" adds the
# Android app. Stops if a file holds the path of the builder's home folder.
set -eu
apk=${1:+$(realpath "$1")}
cd "$(dirname "$0")"
unset CARGO_TARGET_DIR
./build.sh

name=barfoo-linux-$(uname -m)
out=dist/linux/barfoo
rm -rf dist/linux
mkdir -p "$out"
install -m 755 target/release/barfoo "$out/barfoo"
[ -z "$apk" ] || install -m 644 "$apk" "$out/barfoo-remote.apk"

# The libraries that tie it to a system, from the program itself.
glibc=$(objdump -T "$out/barfoo" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -n 1 | cut -d_ -f2)
needs=$(objdump -p "$out/barfoo" | awk '/NEEDED/ && $2 ~ /^lib(av|sw|bluray|gtk|asound|sqlite)/ {print "  " $2}' | sort)
awk -v needs="$needs
  glibc $glibc or later" '$0 == "@NEEDS@" {print needs; next} {print}' linux/README.txt > "$out/README.txt"

# Nothing personal goes out: not in the files, nor inside the app, which is a zip.
[ -z "$apk" ] || unzip -q "$apk" -d dist/linux/apk
if grep -raliE "/home/[a-z0-9._-]+/|/$(id -un)/" dist/linux; then
    echo "package.sh: personal paths in the files above, nothing packed" >&2
    exit 1
fi

# The archive would otherwise name its maker as the files' owner.
tar -C dist/linux --owner=0 --group=0 --numeric-owner --sort=name -cJf "dist/$name.tar.xz" barfoo
rm -rf dist/linux
echo "Packed dist/$name.tar.xz ($(du -h "dist/$name.tar.xz" | cut -f1))"
