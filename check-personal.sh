#!/bin/sh
# Stops a build that is to be given away from naming its maker: looks for home folders in the
# files and folders given, and inside any .apk among them (a zip, so its files are unpacked
# first). Names the files that hold one and fails.
#
#   ./check-personal.sh <file or folder>...
set -eu
[ $# -gt 0 ] || { echo "usage: check-personal.sh <file or folder>..." >&2; exit 2; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
home=${HOME%/}
: > "$tmp/found"

# look <file or folder>: grep gives 1 for "nothing found"; anything above is a failure to look.
look() {
    for how in "-E /home/[a-z0-9._-]+/" "-F $home/" "-F /$(id -un)/"; do
        status=0
        grep -rali "${how%% *}" -e "${how#* }" -- "$1" >> "$tmp/found" || status=$?
        case $status in
            0 | 1) ;;
            *) echo "check-personal.sh: can't search $1" >&2; exit 2 ;;
        esac
    done
}

for f in "$@"; do
    look "$f"
    find "$f" -type f -name '*.apk' > "$tmp/apks"
    while IFS= read -r apk; do
        rm -rf "$tmp/apk"
        unzip -q "$apk" -d "$tmp/apk"
        look "$tmp/apk"
    done < "$tmp/apks"
done

if [ -s "$tmp/found" ]; then
    sort -u "$tmp/found"
    echo "check-personal.sh: personal paths in the files above" >&2
    exit 1
fi
