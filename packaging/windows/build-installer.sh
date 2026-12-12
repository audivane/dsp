#!/usr/bin/env bash
# shellcheck shell=bash
#
# Build the Windows installer (x64, per user) on Linux: the engine,
# supervisor and avdsp with cargo-xwin, then the app and Tauri's NSIS bundle
# with the same runner. See packaging/windows/README.md.
#
# Needs: cargo-xwin with LLVM 19 on PATH (clang-cl, lld-link, llvm-lib,
# llvm-rc), the x86_64-pc-windows-msvc Rust target, NSIS 3.13 (makensis), Node
# and npm.
#
# Usage: packaging/windows/build-installer.sh <driver-helper.exe> [<version>]
#   <driver-helper.exe>  output of build-driver-helper.ps1 on Windows
#   <version>          installer version (default: app/src-tauri/tauri.conf.json)
#   SKIP_NOTICES=1     do not check packaging/windows/THIRD_PARTY_LICENSES.txt
#   AUDIVANE_SIGNER    Authenticode-sign every executable with sign.sh (see
#                      SIGNING.md); unset builds stay unsigned
#
# Output: target/windows-installer/Audivane DSP_<version>_x64-setup.exe
set -euo pipefail

[ "${#}" -ge 1 ] && [ "${#}" -le 2 ] || {
  echo "usage: $0 <driver-helper.exe> [<version>]" >&2
  exit 2
}
helper=$(realpath -- "$1")
[ -s "$helper" ] || { echo "error: build the Windows driver helper first" >&2; exit 2; }
shift

src=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$src"
triple=x86_64-pc-windows-msvc
target=${CARGO_TARGET_DIR:-$src/target}
# Fixed: tauri.installer.json names these paths.
out=$src/target/windows-installer
stage=$out/stage
export CARGO_TERM_COLOR=never

log() { printf '\n==> %s\n' "$*"; }
need() { command -v "$1" >/dev/null || { echo "error: $1 not found ($2)" >&2; exit 1; }; }
need makensis "install NSIS 3.13"
if [[ $(makensis -VERSION) != v3.13* || -z "${NSISDIR:-}" ]] ||
   ! (cd "$NSISDIR" && sha256sum --check --status audivane-runtime.sha256); then
  echo "error: select NSIS 3.13 and run packaging/windows/prepare-nsis-runtime.sh" >&2
  exit 1
fi
need cargo-xwin "see the README"
need clang-cl "LLVM 19 tools on PATH; see the README"
need npm "Node and npm"
need curl "download the pinned Tauri NSIS template"
need python3 "prepare the NSIS template"

log "frontend dependencies"
(cd app && npm ci --no-audit --no-fund --loglevel=error)

if [ "${SKIP_NOTICES:-0}" != 1 ]; then
  log "third-party notices (Windows target)"
  node tools/third-party-notices.mjs --windows --check
fi

# A clean Windows has the UCRT but not the VC++ redistributable. The engine
# binaries link the whole C runtime statically (cargo-xwin adds its own
# flags to this variable); the app gets the same from tauri-build (static
# vcruntime, system UCRT), and crt-static there breaks the WebView2 loader.
log "engine, supervisor and avdsp (release)"
CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="${CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS:-} -C target-feature=+crt-static" \
  cargo xwin build --release --locked --target "$triple" \
  -p audivane-dsp-daemon -p audivane-dsp-cli

log "stage"
rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/licenses" "$stage/docs"
for exe in audivane-dsp audivane-dsp-supervisor avdsp; do
  cp "$target/$triple/release/$exe.exe" "$stage/bin/"
done
cp "$helper" "$stage/bin/audivane-driver-setup.exe"
sign=$src/packaging/windows/sign.sh
if [ -n "${AUDIVANE_SIGNER:-}" ]; then
  log "Authenticode ($AUDIVANE_SIGNER)"
  for exe in audivane-dsp audivane-dsp-supervisor avdsp; do
    "$sign" "$stage/bin/$exe.exe"
  done
  # Sign the helper before its size and hash are pinned below. A helper that
  # build-driver-helper.ps1 already signed on Windows is kept as it is.
  if python3 - "$stage/bin/audivane-driver-setup.exe" <<'PYSIGNED'
import struct
import sys

image = open(sys.argv[1], "rb").read()
header, = struct.unpack_from("<I", image, 0x3c)
magic, = struct.unpack_from("<H", image, header + 24)
directories = header + 24 + (112 if magic == 0x20b else 96)
size, = struct.unpack_from("<I", image, directories + 4 * 8 + 4)
sys.exit(0 if size else 1)
PYSIGNED
  then
    echo "driver helper already signed; kept"
  else
    "$sign" "$stage/bin/audivane-driver-setup.exe"
  fi
fi
curl --fail --silent --show-error --location \
  https://raw.githubusercontent.com/tauri-apps/tauri/tauri-cli-v2.12.4/crates/tauri-bundler/src/bundle/windows/nsis/installer.nsi \
  -o "$stage/tauri-installer.nsi"
python3 packaging/windows/prepare-nsis-template.py "$stage/tauri-installer.nsi" "$stage/installer.nsi"
lic=$stage/licenses
cp windows/driver/LICENSE "$lic/MS-PL-driver.txt"
cp LICENSE "$lic/LICENSE.txt"
cp packaging/windows/THIRD_PARTY_LICENSES.txt "$lic/THIRD_PARTY_LICENSES.txt"
cp app/src/assets/fonts/OFL-IBM-Plex.txt app/src/assets/fonts/OFL-Geist.txt "$lic/"
cp docs/font-licensing.md "$lic/font-licensing.md"
cp app/src/assets/targets/SOURCES.md "$lic/targets-SOURCES.md"
cp app/src/assets/research-targets/SOURCES.md "$lic/research-targets-SOURCES.md"
cp docs/control-plane.md "$stage/docs/control-plane.md"

# Tauri removes NSISDIR on its MakeNSIS child. Restore the verified data
# directory at that boundary so the stock runtime cannot be picked up.
nsis_wrapper=$(mktemp -d)
trap 'rm -rf -- "$nsis_wrapper"' EXIT
export AUDIVANE_NSIS_COMPILER="$(realpath "$NSISDIR/audivane-makensis")"
export AUDIVANE_NSIS_DATA="$(realpath "$NSISDIR")"
# When signing, Tauri copies and signs the NSIS plugins from NSIS_PATH.
export NSIS_PATH="$AUDIVANE_NSIS_DATA"
cat > "$nsis_wrapper/makensis" <<'EOF'
#!/bin/sh
NSISDIR="$AUDIVANE_NSIS_DATA" exec "$AUDIVANE_NSIS_COMPILER" "$@"
EOF
chmod +x "$nsis_wrapper/makensis"
export PATH="$nsis_wrapper:$PATH"

log "app and installer (Tauri NSIS)"
configs=(--config ../packaging/windows/tauri.installer.json)
if [ -n "${1:-}" ]; then
  configs+=(--config "{\"version\":\"$1\"}")
fi
# Tauri runs the same hook for the app, the uninstaller and the installer.
if [ -n "${AUDIVANE_SIGNER:-}" ]; then
  configs+=(--config "$(python3 -c 'import json, sys; print(json.dumps({"bundle": {"windows": {"signCommand": {"cmd": sys.argv[1], "args": ["%1"]}}}}))' "$sign")")
fi
(cd app && npx tauri build --runner cargo-xwin --target "$triple" --bundles nsis \
  "${configs[@]}" -- --profile release-ui --locked)

setup=$(find "$target/$triple/release-ui/bundle/nsis" -maxdepth 1 -name '*-setup.exe' -newer "$stage/bin/avdsp.exe" | head -1)
[ -n "$setup" ] || { echo "error: no installer under $target/$triple/release-ui/bundle/nsis" >&2; exit 1; }
python3 - "$NSISDIR/Stubs/lzma_solid-x86-unicode" "$setup" <<'PYVERIFY'
from pathlib import Path
import struct
import sys

def code_section(path):
    image = Path(path).read_bytes()
    header, = struct.unpack_from("<I", image, 0x3c)
    count, = struct.unpack_from("<H", image, header + 6)
    optional_size, = struct.unpack_from("<H", image, header + 20)
    first = header + 24 + optional_size
    for offset in range(first, first + 40 * count, 40):
        if image[offset:offset + 8].rstrip(b"\0") == b".text":
            size, start = struct.unpack_from("<II", image, offset + 16)
            return image[start:start + size]
    sys.exit("The NSIS image has no code section.")

if code_section(sys.argv[1]) != code_section(sys.argv[2]):
    sys.exit("The package does not contain the verified NSIS runtime.")
PYVERIFY
cp "$setup" "$out/"
log "built $out/$(basename "$setup")"
