# For the other scripts: where setup-deps.sh put the libraries, and the processor barfoo is for.
deps=${BARFOO_DEPS:-/opt/barfoo-deps}
env=$deps/env
case ${BARFOO_ARCH:-$(uname -m)} in arm64) target=aarch64-apple-darwin ;; *) target=x86_64-apple-darwin ;; esac
export MACOSX_DEPLOYMENT_TARGET=11.0 CARGO_BUILD_TARGET=$target
export PKG_CONFIG=$deps/tools/bin/pkg-config PKG_CONFIG_LIBDIR=$env/lib/pkgconfig:$env/share/pkgconfig PKG_CONFIG_ALLOW_CROSS=1
unset PKG_CONFIG_PATH
export RUSTFLAGS="--remap-path-prefix=$HOME=~ --remap-path-prefix=$PWD=barfoo -L native=$env/lib -C link-arg=-Wl,-headerpad_max_install_names -C link-arg=-Wl,-rpath,$env/lib"
