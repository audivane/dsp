#!/usr/bin/env bash
# Private Linux x86_64 file-processing tools. Adapted from Audivane ABX
# desktop-final tools/build_ffmpeg.sh. Uses FFmpeg's native MP2 encoder, as
# in ABX web. LDAC uses a separate helper. No audio hardware or network I/O
# is enabled in FFmpeg.
#
# Requirements: gcc, make, glibc static development files, pkg-config,
# meson, ninja, tar, xz, curl, sha256sum, binutils and Python 3.
# Tested with GCC 13, Meson 1.13.1 and Ninja 1.13.2.
# Usage: CC=gcc-13 rigpace build -- packaging/release/offline-tools.sh OUTPUT_DIR
# A populated OUTPUT_DIR/archives permits a completely offline build.
set -euo pipefail
export LC_ALL=C TZ=UTC SOURCE_DATE_EPOCH=1704067200
out=$(realpath -m "${1:?provide an output directory}")
jobs=${RIGPACE_CPUS:-${JOBS:-4}}
[[ $(uname -sm) == 'Linux x86_64' ]] || { echo "Linux x86_64 required" >&2; exit 1; }
mkdir -p "$out"/{archives,bin}
build=$(mktemp -d "$out/build.XXXXXXXX")
trap 'rm -rf "$build"' EXIT
cd "$build"
prefix=$build/prefix
export PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig" PKG_CONFIG_PATH=
export CFLAGS="-O2 -g0 -ffile-prefix-map=$build=/build -ffunction-sections -fdata-sections"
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
unpack liblc3-1.1.3.tar.gz https://github.com/google/liblc3/archive/refs/tags/v1.1.3.tar.gz \
    276752ff54ce6a77d54ec133397b9d7e71f90caf3d9afa32d8b0e891b8ecb8af
unpack libogg-1.3.5.tar.xz https://downloads.xiph.org/releases/ogg/libogg-1.3.5.tar.xz \
    c4d91be36fc8e54deae7575241e03f4211eb102afb3fc0775fbbc1b740016705
unpack libvorbis-1.3.7.tar.xz https://downloads.xiph.org/releases/vorbis/libvorbis-1.3.7.tar.xz \
    b33cc4934322bcbf6efcbacf49e3ca01aadbea4114ec9589d1b1e9d20f72954b
unpack opus-1.5.2.tar.gz https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz \
    65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1
unpack lame-3.100.tar.gz https://deb.debian.org/debian/pool/main/l/lame/lame_3.100.orig.tar.gz \
    ddfe36cab873794038ae2c1210557ad34857a4b6bdc515785d1da9e175b1da1e

library() (
    cd "$1"
    shift
    ./configure --prefix="$prefix" --disable-shared --enable-static "$@"
    make -j"$jobs"
    make install
)
library libogg-1.3.5 --disable-docs
library libvorbis-1.3.7 --disable-docs --disable-examples --disable-oggtest
library opus-1.5.2 --disable-doc --disable-extra-programs
# The legacy LAME configure checks predate C23.
CFLAGS="$CFLAGS -std=gnu17" library lame-3.100 --disable-frontend
meson setup lc3-build liblc3-1.1.3 --prefix="$prefix" --libdir=lib \
    --buildtype=release --default-library=static -Dtools=false -Dpython=false
ninja -C lc3-build -j"$jobs" install

# Keep paths in --configuration relative. Exclude device drivers, network
# protocols, video codecs and optional system plugins. Keep PCM/ADPCM
# decoders for WAV/AIFF/CAF, plus the lossless and compressed sources the
# desktop file picker accepts.
cd ffmpeg-9.0.2
# For an unknown-length PCM pipe, av_rescale_q(AV_NOPTS_VALUE, ...)
# can truncate to one sample in the LC3 header. The demuxer treats zero
# as open-ended and reads the whole stream, including the final packet.
python3 - <<'PYCODE'
from pathlib import Path
lc3 = Path("libavformat/lc3.c")
source = lc3.read_text()
old = "uint32_t nb_samples = av_rescale_q("
if source.count(old) != 1:
    raise SystemExit("Unexpected LC3 muxer version")
lc3.write_text(source.replace(old, "uint32_t nb_samples = st->duration <= 0 ? 0 : av_rescale_q("))
PYCODE
./configure --cc="${CC:-gcc}" --disable-autodetect --disable-everything \
    --disable-shared --enable-static --enable-small --disable-debug --disable-doc \
    --disable-network --disable-avdevice --disable-swscale --disable-ffplay --disable-x86asm \
    --pkg-config-flags=--static --extra-cflags=-I../prefix/include --extra-ldflags=-L../prefix/lib \
    --enable-libopus --enable-libmp3lame --enable-libvorbis --enable-liblc3 \
    --enable-protocol=file,pipe,fd \
    --enable-demuxer='pcm_*,wav,aiff,flac,mp3,ogg,mov,aac,matroska,wv,ape,caf,sbc,aptx,aptx_hd,lc3' \
    --enable-muxer=pcm_s16le,pcm_s24le,pcm_s32le,pcm_f32le,wav,flac,mp3,mp2,ipod,mov,mp4,adts,ogg,opus,sbc,aptx,aptx_hd,lc3 \
    --enable-parser=aac,aac_latm,ac3,flac,mpegaudio,opus,sbc,vorbis,dca,mlp \
    --enable-decoder='pcm_*,adpcm_*,aac,aac_latm,ac3,eac3,alac,ape,flac,mp1float,mp2float,mp3float,mp3on4float,opus,vorbis,wavpack,libopus,liblc3,sbc,aptx,aptx_hd,dca,truehd,mlp,tta,wmav1,wmav2,wmapro,wmalossless,speex' \
    --enable-encoder=pcm_s16le,pcm_s24le,pcm_s32le,pcm_f32le,flac,aac,libopus,libmp3lame,libvorbis,liblc3,mp2,sbc,aptx,aptx_hd \
    --enable-filter=pan,atrim,apad,aresample,anull,anullsrc,asetpts,adelay,aeval,volume,sine \
    --enable-bsf=aac_adtstoasc
make -j"$jobs" LDEXEFLAGS=-static-pie ffmpeg ffprobe
strip ffmpeg ffprobe

# Exercise the private pair by explicit path. Only generated data reaches
# local files and pipes. No system FFmpeg is needed for this smoke test.
for tool in ffmpeg ffprobe; do
    if grep -aFq -- "$build" "$tool"; then
        echo "$tool embeds a build path" >&2
        exit 1
    fi
    if readelf -d "$tool" | grep NEEDED; then
        echo "$tool has a dynamic dependency" >&2
        exit 1
    fi
done

python3 - <<'PY'
import json
import math
import struct
import subprocess as sp
from pathlib import Path

def transcode(*args, data=b""):
    return sp.check_output(["./ffmpeg", "-nostdin", "-v", "error", "-xerror",
                            "-threads", "1", "-filter_threads", "1", *args], input=data)

rate = 48000
pcm = b"".join(struct.pack("<ff", .1 * math.sin(i*.07), .1 * math.sin(i*.13))
               for i in range(46080))
for encoder, mux, demux in (
    ("libmp3lame", "mp3", "mp3"), ("aac", "ipod", "mov"),
    ("libvorbis", "ogg", "ogg"), ("libopus", "opus", "ogg"),
    ("mp2", "mp2", "mp3"), ("liblc3", "lc3", "lc3"),
    ("sbc", "sbc", "sbc"), ("aptx", "aptx", "aptx"), ("aptx_hd", "aptx_hd", "aptx_hd"),
):
    options = [] if encoder.startswith("aptx") else ["-b:a", "128k"]
    if encoder == "libopus":
        options.extend(["-application", "lowdelay"])
    if encoder == "liblc3":
        options.extend(["-frame_duration", "10"])
    target = f"test.{mux}"
    transcode("-f", "f32le", "-ar", str(rate), "-ac", "2", "-i", "pipe:0",
              "-c:a", encoder, *options, "-f", mux, "-y", target, data=pcm)
    args = ["-sample_rate", str(rate)] if encoder.startswith("aptx") else []
    result = transcode("-f", demux, *args, "-i", target, "-ac", "2", "-ar", str(rate),
                       "-f", "f32le", "pipe:1")
    if abs(len(result) - len(pcm)) > 2048*8 or not any(result):
        raise SystemExit(f"{encoder}: empty or truncated round trip")
    print(encoder, len(result)//8, "decoded frames")
    Path(target).unlink()

# Desktop FLAC delivery uses a seekable descriptor and verifies 24-bit PCM.
raw = bytes(range(256)) * 3
with open("test.flac", "wb") as out:
    sp.run(["./ffmpeg", "-v", "error", "-f", "s24le", "-ar", str(rate), "-ac", "2",
            "-i", "pipe:0", "-c:a", "flac", "-f", "flac", "-fd", "1", "fd:"],
           input=raw, stdout=out, check=True)
info = json.loads(sp.check_output(["./ffprobe", "-v", "error", "-of", "json",
    "-show_entries", "stream=sample_rate,channels", "test.flac"]))
if info["streams"][0]["sample_rate"] != str(rate) or info["streams"][0]["channels"] != 2:
    raise SystemExit("Incorrect FLAC metadata")
if transcode("-i", "test.flac", "-f", "s24le", "pipe:1") != raw:
    raise SystemExit("FLAC verification failed")
PY
for tool in ffmpeg ffprobe; do
    install -m 0755 "$tool" "$out/bin/$tool.new"
    mv "$out/bin/$tool.new" "$out/bin/$tool"
done
(cd "$out/bin" && sha256sum ffmpeg ffprobe)
