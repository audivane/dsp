#!/usr/bin/env bash
# Build the ABX helper from its pinned source and the same two archives used by web ABX.
set -euo pipefail
abx=${1:?path to abx checkout}
out=${2:?output bin directory}
source_dir=${3:-"$abx/build/browser-materials/sources"}
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/enc" "$work/dec" "$out"
(
  cd "$source_dir"
  sha256sum -c - <<'SUMS'
42bbfb8a65ca1a86160177e3a33abb1969b3d8b015aaca9336774bb9c0f70379  libldac-eeee1a3f.tar.gz
c6a1cde751cb18f69ccf7d8817f24972560be4e62b3fdbe75159c1207bc5a046  libldacdec-7f3bd6cc.tar.gz
SUMS
  tar xf libldac-eeee1a3f.tar.gz -C "$work/enc"
  tar xf libldacdec-7f3bd6cc.tar.gz --strip-components=1 -C "$work/dec"
)
git -C "$abx" show f2e9d2db4b91382c250d46938434f9edbdbaac04:tools/ldac_helper.c >"$work/helper.c"
"${CC:-cc}" -O2 -std=gnu11 -fno-strict-aliasing -s -ffile-prefix-map="$work"=. \
  -DLDAC_HELPER_VERSION='"1.0.0"' \
  -DLDAC_HELPER_LIBLDAC_COMMIT='"eeee1a3f5f8df1282e3a6d297085885fd886737b"' \
  -DLDAC_HELPER_LIBLDACDEC_COMMIT='"7f3bd6cc1586b764b02f2e4f20b16c7ff18758b9"' \
  -I"$work/enc/inc" -I"$work/enc/src" -I"$work/dec" \
  "$work/helper.c" "$work/enc/src/"{ldaclib,ldacBT}.c \
  "$work/dec/"{libldacdec,bit_allocation,huffCodes,bit_reader,utility,imdct,spectrum}.c \
  -lm -o "$work/ldac_helper"
"$work/ldac_helper" --version
install -m755 "$work/ldac_helper" "$out/"
