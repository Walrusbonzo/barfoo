#!/bin/sh
# Builds barfoo (without its GTK window) for one Android ABI and copies it, with the FFmpeg
# libraries, into the app's jniLibs, where Android installs them as runnable files.
#
#   android/native/build-engine.sh arm64-v8a|armeabi-v7a|x86_64 [debug]
#
# The release engine goes into every APK. A debug one goes to src/debug, which only debug APKs
# take (instead of the release one, until that is built again), so a release APK can't hold it.
#
# Needs android/native/build-deps.sh for the same ABI first, and rustup's toolchain with the
# Android targets (~/.cargo/bin; the system Rust has no Android standard library).
set -eu

ABI=${1:?usage: build-engine.sh arm64-v8a|armeabi-v7a|x86_64 [debug]}
PROFILE=${2:-release}
DEPS=${DEPS:-$HOME/Android/barfoo-deps}
NDK=${NDK:-$(ls -d "$HOME"/Android/ndk/* | sort -V | tail -1)}
API=26
case $ABI in
    arm64-v8a) TARGET=aarch64-linux-android; CLANG=$TARGET ;;
    armeabi-v7a) TARGET=thumbv7neon-linux-androideabi; CLANG=armv7a-linux-androideabi ;;
    x86_64) TARGET=x86_64-linux-android; CLANG=$TARGET ;;
    *) echo "unknown ABI $ABI" >&2; exit 1 ;;
esac
case $PROFILE in
    release) FLAG=--release; SET=main ;;
    debug) FLAG=; SET=debug ;;
    *) echo "unknown profile $PROFILE" >&2; exit 1 ;;
esac
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
BIN=$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin
T=$(echo $TARGET | tr - _)
TU=$(echo $T | tr a-z A-Z)

# What cargo-ndk would set: compilers for C code in crates (SQLite) and for FFmpeg's bindings.
export "CC_$T=$BIN/$CLANG$API-clang"
export "AR_$T=$BIN/llvm-ar"
export "CARGO_TARGET_${TU}_LINKER=$BIN/$CLANG$API-clang"
export CARGO_NDK_SYSROOT_PATH="$NDK/toolchains/llvm/prebuilt/linux-x86_64/sysroot"
export BINDGEN_EXTRA_CLANG_ARGS="--sysroot=$CARGO_NDK_SYSROOT_PATH --target=$CLANG$API"
if [ "$ABI" = armeabi-v7a ]; then
    # The bindings' stand-in for Vulkan's header checks a size that only 64-bit CPUs have. barfoo uses
    # none of it.
    BINDGEN_EXTRA_CLANG_ARGS="$BINDGEN_EXTRA_CLANG_ARGS '-D_Static_assert(a, b)='"
    # NEON's intrinsics aren't stable in Rust for these CPUs: this allows them for barfoo alone.
    export RUSTC_BOOTSTRAP=barfoo
fi
export FFMPEG_DIR="$DEPS/$ABI"
export PKG_CONFIG_ALLOW_CROSS=1
# Where build-deps.sh's static libraries are (libsmb2, libnfs, libbluray), and no home-folder
# paths in panic messages (as build.sh does on Linux).
export RUSTFLAGS="-L native=$DEPS/$ABI/lib --remap-path-prefix=$HOME=~ --remap-path-prefix=$REPO=barfoo"

cd "$REPO"
unset CARGO_TARGET_DIR
"$HOME/.cargo/bin/cargo" build $FLAG --locked --no-default-features --target $TARGET

# A debug engine isn't given away, and its debug information names the builder's folders.
if [ "$PROFILE" = release ]; then
    ./check-personal.sh "target/$TARGET/release/barfoo" "$DEPS/$ABI"/lib/lib*.so
fi

# Android only installs files named lib*.so from jniLibs, and makes them runnable.
JNI=$REPO/android/app/src/$SET/jniLibs/$ABI
rm -rf "$REPO/android/app/src/debug/jniLibs/$ABI"
mkdir -p "$JNI"
cp "target/$TARGET/$PROFILE/barfoo" "$JNI/libbarfoo.so"
for l in avcodec avdevice avformat avutil avfilter swresample swscale; do
    cp "$DEPS/$ABI/lib/lib$l.so" "$JNI/"
done
echo "Engine in $JNI"
