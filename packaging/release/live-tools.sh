#!/usr/bin/env bash
# Private worker codecs for Linux x86_64. Uses the same source cache and
# compiler requirements as offline-tools.sh, without Meson or static glibc.
# Usage: CC=gcc-13 rigpace build -- packaging/release/live-tools.sh OUTPUT_DIR
# For distribution run this inside the Ubuntu 24.04 release root with
# OUTPUT_DIR/archives populated. A newer host libm can raise the glibc floor.
set -euo pipefail
export LC_ALL=C TZ=UTC SOURCE_DATE_EPOCH=1704067200
src=$(realpath "$(dirname "$0")/live")
out=$(realpath -m "${1:?provide an output directory}")
jobs=${RIGPACE_CPUS:-${JOBS:-4}}
export CC=${CC:-gcc}
[[ $(uname -sm) == 'Linux x86_64' ]] || { echo "Linux x86_64 required" >&2; exit 1; }
mkdir -p "$out"/{archives,bin}
build=$(mktemp -d "$out/build.XXXXXXXX")
trap 'rm -rf "$build"' EXIT
cd "$build"
prefix=$build/prefix
export PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig" PKG_CONFIG_PATH=
export CFLAGS="-O2 -g0 -fPIC -ffile-prefix-map=$build=/build -ffunction-sections -fdata-sections"
export LDFLAGS="-Wl,--gc-sections"

# Check every cached archive, including local copies from the ABX build.
unpack() {
    local name=$1 url=$2 digest=$3 file=$out/archives/$1
    if [[ ! -f $file ]]; then
        curl -fsSL --retry 3 --connect-timeout 30 "$url" -o "$build/$name"
        echo "$digest  $build/$name" | sha256sum -c -
        mv "$build/$name" "$file"
    fi
    echo "$digest  $file" | sha256sum -c -
    tar xf "$file"
}

unpack ffmpeg-9.0.2.tar.xz https://ffmpeg.org/releases/ffmpeg-9.0.2.tar.xz \
    8c3850283eb25fa026482078a04051e0be17347b09ef81a0849bec15a96e002e
unpack libogg-1.3.5.tar.xz https://downloads.xiph.org/releases/ogg/libogg-1.3.5.tar.xz \
    c4d91be36fc8e54deae7575241e03f4211eb102afb3fc0775fbbc1b740016705
unpack libvorbis-1.3.7.tar.xz https://downloads.xiph.org/releases/vorbis/libvorbis-1.3.7.tar.xz \
    b33cc4934322bcbf6efcbacf49e3ca01aadbea4114ec9589d1b1e9d20f72954b
unpack lame-3.100.tar.gz https://deb.debian.org/debian/pool/main/l/lame/lame_3.100.orig.tar.gz \
    ddfe36cab873794038ae2c1210557ad34857a4b6bdc515785d1da9e175b1da1e

library() (
    cd "$1"
    shift
    ./configure --prefix="$prefix" --disable-shared --enable-static "$@"
    make -j"$jobs"
    make install
)
library libogg-1.3.5
library libvorbis-1.3.7 --disable-docs --disable-examples --disable-oggtest
# The legacy LAME configure checks predate C23.
CFLAGS="$CFLAGS -std=gnu17" library lame-3.100 --disable-frontend

# Only raw compressed packets cross between the encoder and decoder.
cd ffmpeg-9.0.2
./configure --cc="$CC" --disable-autodetect --disable-everything \
    --disable-shared --enable-static --enable-pic --enable-small --disable-debug \
    --disable-doc --disable-programs --disable-network --disable-avdevice \
    --disable-avformat --disable-avfilter --disable-swscale --disable-swresample \
    --disable-x86asm --pkg-config-flags=--static \
    --extra-cflags=-I../prefix/include --extra-ldflags=-L../prefix/lib \
    --enable-libmp3lame --enable-libvorbis \
    --enable-encoder=aac,libmp3lame,mp2,libvorbis \
    --enable-decoder=aac,mp3float,mp2float,vorbis
make -j"$jobs" libavcodec/libavcodec.a libavutil/libavutil.a

name=libaudivane-codecs.so
"$CC" $CFLAGS -std=c17 -Wall -Wextra -Werror -I. -shared -o "$name" \
    "$src/codecs.c" libavcodec/libavcodec.a libavutil/libavutil.a \
    "$prefix"/lib/{libmp3lame,libvorbisenc,libvorbis,libogg}.a -lm -pthread \
    $LDFLAGS -Wl,-z,defs,-z,now,-z,relro,--exclude-libs,ALL,-soname,"$name"
strip --strip-unneeded "$name"

if grep -aFq -- "$build" "$name"; then
    echo "$name embeds a build path" >&2
    exit 1
fi
if readelf -d "$name" | grep NEEDED | grep -Ev '\[(libc\.so\.6|libm\.so\.6|libpthread\.so\.0)\]'; then
    echo "$name has an unexpected dynamic dependency" >&2
    exit 1
fi
diff -u <(printf '%s\n' avlive_close avlive_open avlive_push) \
    <(nm -D --defined-only --format=posix "$name" | cut -d' ' -f1 | sort)
"$CC" -O2 -std=c17 -Wall -Wextra -Werror "$src/test.c" "./$name" -lm -o test-live
LD_LIBRARY_PATH=. ./test-live
mv -f "$name" "$out/bin/$name"
(cd "$out/bin" && sha256sum "$name")
