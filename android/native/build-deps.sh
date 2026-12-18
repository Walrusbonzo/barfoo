#!/bin/sh
# Builds the C libraries Player mode needs (FFmpeg, libsmb2) for one Android ABI.
#
#   android/native/build-deps.sh arm64-v8a     (phones and tablets)
#   android/native/build-deps.sh x86_64        (the emulator)
#
# Sources are unpacked in $DEPS/src (default ~/Android/barfoo-deps), results go to
# $DEPS/<abi>/{include,lib}. The compilers are found through PATH, so the NDK's location
# doesn't end up in FFmpeg's configuration string.
set -eu

ABI=${1:?usage: build-deps.sh arm64-v8a|x86_64}
DEPS=${DEPS:-$HOME/Android/barfoo-deps}
NDK=${NDK:-$(ls -d "$HOME"/Android/ndk/* | sort -V | tail -1)}
API=26
FFMPEG=ffmpeg-9.1
SMB2=libsmb2-6.0.0

case $ABI in
    arm64-v8a) TRIPLE=aarch64-linux-android; ARCH=aarch64; ASM= ;;
    x86_64) TRIPLE=x86_64-linux-android; ARCH=x86_64; ASM=--disable-x86asm ;;
    *) echo "unknown ABI $ABI" >&2; exit 1 ;;
esac

OUT=$DEPS/$ABI
BUILD=$DEPS/build/$ABI
mkdir -p "$OUT" "$BUILD"
PATH=$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin:$PATH
export PATH
JOBS=$(nproc)

# FFmpeg: shared libraries, decoders and demuxers only (barfoo encodes through subprocesses,
# and its spdif muxer is the one muxer it needs).
if [ ! -e "$OUT/lib/libavcodec.so" ]; then
mkdir -p "$BUILD/ffmpeg"
cd "$BUILD/ffmpeg"
"$DEPS/src/$FFMPEG/configure" \
    --prefix=/ --target-os=android --arch=$ARCH --enable-cross-compile \
    --cc=$TRIPLE$API-clang --cxx=$TRIPLE$API-clang++ --ar=llvm-ar --nm=llvm-nm \
    --ranlib=llvm-ranlib --strip=llvm-strip \
    --enable-shared --disable-static --enable-pic $ASM \
    --disable-programs --disable-doc --disable-network \
    --disable-encoders --disable-muxers --enable-muxer=spdif \
    --disable-hwaccels --disable-indevs --disable-outdevs --disable-filters \
    --enable-filter=aresample --enable-filter=anull --enable-filter=abuffer --enable-filter=abuffersink \
    --disable-debug
make -j"$JOBS"
make install DESTDIR="$OUT"
fi

# libsmb2 (SMB2/3 client): static, linked into barfoo.
mkdir -p "$BUILD/smb2"
cd "$BUILD/smb2"
cmake "$DEPS/src/$SMB2" -DCMAKE_TOOLCHAIN_FILE="$NDK/build/cmake/android.toolchain.cmake" \
    -DANDROID_ABI=$ABI -DANDROID_PLATFORM=android-$API -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_C_FLAGS="-include errno.h" -DBUILD_SHARED_LIBS=OFF -DENABLE_EXAMPLES=OFF -DCMAKE_INSTALL_PREFIX="$OUT" >/dev/null
make -j"$JOBS"
make install >/dev/null

echo "Built into $OUT"
