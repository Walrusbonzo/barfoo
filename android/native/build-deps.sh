#!/bin/sh
# Builds the C libraries Player mode needs (libbluray, libsoxr, LAME, FFmpeg, libsmb2, libnfs) for
# one Android ABI.
#
#   android/native/build-deps.sh arm64-v8a     (phones and tablets)
#   android/native/build-deps.sh armeabi-v7a   (devices whose Android is 32-bit only)
#   android/native/build-deps.sh x86_64        (the emulator)
#
# Sources are unpacked in $DEPS/src (default ~/Android/barfoo-deps), results go to
# $DEPS/<abi>/{include,lib}. The compilers are found through PATH, so the NDK's location
# doesn't end up in FFmpeg's configuration string.
set -eu

ABI=${1:?usage: build-deps.sh arm64-v8a|armeabi-v7a|x86_64}
DEPS=${DEPS:-$HOME/Android/barfoo-deps}
NDK=${NDK:-$(ls -d "$HOME"/Android/ndk/* | sort -V | tail -1)}
API=26
FFMPEG=ffmpeg-9.1
SMB2=libsmb2-6.0.0
NFS=libnfs-libnfs-8.1.0
BLURAY=libbluray-1.5.0
UDFREAD=libudfread-1.2.0
SOXR=soxr-0.1.3-Source
LAME=lame-4.1
# What FFmpeg is and is built with: a change rebuilds it, and so does a new LAME. For a new version
# of one of the others, delete its library in $OUT/lib first.
FFMPEG_WITH="$FFMPEG libbluray libsoxr $LAME aac"
MESON=${MESON:-$DEPS/venv/bin/meson}

case $ABI in
    arm64-v8a) TRIPLE=aarch64-linux-android; CC=$TRIPLE$API-clang; ARCH=aarch64; ASM= ;;
    # Its compiler has another name than its triple. Only for CPUs with NEON, as barfoo is.
    armeabi-v7a) TRIPLE=arm-linux-androideabi; CC=armv7a-linux-androideabi$API-clang; ARCH=arm; ASM="--cpu=armv7-a --enable-neon" ;;
    x86_64) TRIPLE=x86_64-linux-android; CC=$TRIPLE$API-clang; ARCH=x86_64; ASM=--disable-x86asm ;;
    *) echo "unknown ABI $ABI" >&2; exit 1 ;;
esac

OUT=$DEPS/$ABI
BUILD=$DEPS/build/$ABI
mkdir -p "$OUT" "$BUILD"
PATH=$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin:$PATH
export PATH
JOBS=$(nproc)

# libbluray, with libudfread built into it (for ISO images). Static: Meson gives shared
# libraries versioned names (libbluray.so.3), which an APK can't carry. It ends up inside
# libavformat (FFmpeg's bluray: input) and inside barfoo (titles, chapters, seeking).
# No BD-J (Java menus), fonts or XML metadata: barfoo uses none of them.
if [ ! -e "$OUT/lib/libbluray.a" ]; then
[ -e "$DEPS/src/$BLURAY/subprojects/libudfread" ] || {
    mkdir -p "$DEPS/src/$BLURAY/subprojects"
    ln -s "../../$UDFREAD" "$DEPS/src/$BLURAY/subprojects/libudfread"
}
CROSS=$BUILD/meson-cross.ini
cat > "$CROSS" <<EOF
[binaries]
c = '$CC'
ar = 'llvm-ar'
strip = 'llvm-strip'
pkg-config = 'false'

[host_machine]
system = 'android'
cpu_family = '$ARCH'
cpu = '$ARCH'
endian = 'little'
EOF
rm -rf "$BUILD/bluray"
"$MESON" setup "$BUILD/bluray" "$DEPS/src/$BLURAY" --cross-file "$CROSS" \
    --prefix="$OUT" --libdir=lib --buildtype=release -Ddefault_library=static -Db_staticpic=true \
    -Denable_tools=false -Denable_examples=false -Dbdj_jar=disabled -Dembed_udfread=true \
    -Dfreetype=disabled -Dfontconfig=disabled -Dlibxml2=disabled >/dev/null
"$MESON" install -C "$BUILD/bluray" >/dev/null
rm -f "$OUT/lib/.ffmpeg-with"
fi

# libsoxr, the SoX resampler barfoo asks libswresample for (DSD to PCM, rate limits). Static,
# into libswresample. Default options, as distributions build it, but no OpenMP (speed only).
# Its CMakeLists predates CMake 3.5, which current CMake refuses without the policy setting.
if [ ! -e "$OUT/lib/libsoxr.a" ]; then
rm -rf "$BUILD/soxr"
mkdir -p "$BUILD/soxr"
cd "$BUILD/soxr"
cmake "$DEPS/src/$SOXR" -DCMAKE_TOOLCHAIN_FILE="$NDK/build/cmake/android.toolchain.cmake" \
    -DANDROID_ABI=$ABI -DANDROID_PLATFORM=android-$API -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_POLICY_VERSION_MINIMUM=3.5 -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DBUILD_SHARED_LIBS=OFF -DBUILD_TESTS=OFF -DBUILD_EXAMPLES=OFF -DWITH_OPENMP=OFF \
    -DWITH_LSR_BINDINGS=OFF -DCMAKE_INSTALL_PREFIX="$OUT" >/dev/null
make -j"$JOBS"
make install >/dev/null
fi

# LAME, the MP3 encoder: static, into libavcodec, where barfoo reaches it as FFmpeg's
# libmp3lame encoder. The library only: no program, and no MP3 decoder of its own. Its
# assertions name the source files, which without the prefix map would hold this folder's path.
if [ "$(cat "$OUT/lib/.lame-version" 2>/dev/null)" != "$LAME" ]; then
rm -rf "$BUILD/lame"
mkdir -p "$BUILD/lame"
cd "$BUILD/lame"
CC=$CC AR=llvm-ar RANLIB=llvm-ranlib CPPFLAGS="-fmacro-prefix-map=$DEPS/src/=" \
"$DEPS/src/$LAME/configure" \
    --host=$TRIPLE --prefix="$OUT" --disable-shared --enable-static --with-pic \
    --disable-frontend --disable-decoder >/dev/null
make -j"$JOBS" >/dev/null
make install >/dev/null
echo "$LAME" > "$OUT/lib/.lame-version"
rm -f "$OUT/lib/.ffmpeg-with"
fi

# FFmpeg: shared libraries, decoders and demuxers, and the little barfoo writes with: the
# spdif muxer, and MP3 (LAME) and AAC encoding with their mp3 and ipod (M4A) muxers. With
# libbluray for Blu-ray discs and libsoxr for resampling. libsoxr is found by paths relative to the build folder: FFmpeg keeps its
# configure options in the library, and an absolute path would put this folder's in it.
if [ "$(cat "$OUT/lib/.ffmpeg-with" 2>/dev/null)" != "$FFMPEG_WITH" ]; then
rm -rf "$BUILD/ffmpeg"
mkdir -p "$BUILD/ffmpeg"
cd "$BUILD/ffmpeg"
PKG_CONFIG_LIBDIR="$OUT/lib/pkgconfig" PKG_CONFIG_PATH= \
"$DEPS/src/$FFMPEG/configure" \
    --prefix=/ --target-os=android --arch=$ARCH --enable-cross-compile \
    --cc=$CC --cxx=$CC++ --ar=llvm-ar --nm=llvm-nm \
    --ranlib=llvm-ranlib --strip=llvm-strip \
    --enable-shared --disable-static --enable-pic $ASM \
    --disable-programs --disable-doc --disable-network \
    --disable-encoders --disable-muxers --enable-muxer=spdif \
    --enable-libmp3lame --enable-encoder=libmp3lame --enable-encoder=aac \
    --enable-muxer=mp3 --enable-muxer=ipod --enable-protocol=file \
    --disable-hwaccels --disable-indevs --disable-outdevs --disable-filters \
    --enable-filter=aresample --enable-filter=anull --enable-filter=abuffer --enable-filter=abuffersink \
    --enable-libbluray --pkg-config=pkg-config --pkg-config-flags=--static --enable-libsoxr --extra-libs=-lm \
    --extra-cflags=-I../../../$ABI/include --extra-ldflags=-L../../../$ABI/lib \
    --disable-debug
make -j"$JOBS"
make install DESTDIR="$OUT"
echo "$FFMPEG_WITH" > "$OUT/lib/.ffmpeg-with"
fi

# libsmb2 (SMB2/3 client): static, linked into barfoo.
mkdir -p "$BUILD/smb2"
cd "$BUILD/smb2"
cmake "$DEPS/src/$SMB2" -DCMAKE_TOOLCHAIN_FILE="$NDK/build/cmake/android.toolchain.cmake" \
    -DANDROID_ABI=$ABI -DANDROID_PLATFORM=android-$API -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_C_FLAGS="-include errno.h" -DBUILD_SHARED_LIBS=OFF -DENABLE_EXAMPLES=OFF -DCMAKE_INSTALL_PREFIX="$OUT" >/dev/null
make -j"$JOBS"
make install >/dev/null

# libnfs (NFS v3 and v4 client): static, linked into barfoo. No RPC-with-TLS.
if [ ! -e "$OUT/lib/libnfs.a" ]; then
rm -rf "$BUILD/nfs"
mkdir -p "$BUILD/nfs"
cd "$BUILD/nfs"
cmake "$DEPS/src/$NFS" -DCMAKE_TOOLCHAIN_FILE="$NDK/build/cmake/android.toolchain.cmake" \
    -DANDROID_ABI=$ABI -DANDROID_PLATFORM=android-$API -DCMAKE_BUILD_TYPE=Release \
    -DBUILD_SHARED_LIBS=OFF -DENABLE_TLS=OFF -DENABLE_UTILS=OFF -DENABLE_EXAMPLES=OFF \
    -DENABLE_TESTS=OFF -DENABLE_DOCUMENTATION=OFF -DCMAKE_INSTALL_PREFIX="$OUT" >/dev/null
make -j"$JOBS"
make install >/dev/null
fi

echo "Built into $OUT"
