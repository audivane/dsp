#!/usr/bin/env bash
# shellcheck shell=bash
#
# Build the Windows installer (x64, per user, unsigned) on Linux: the engine,
# supervisor and avdsp with cargo-xwin, then the app and Tauri's NSIS bundle
# with the same runner. See packaging/windows/README.md.
#
# Needs: cargo-xwin with LLVM 19 on PATH (clang-cl, lld-link, llvm-lib,
# llvm-rc), the x86_64-pc-windows-msvc Rust target, NSIS (makensis), Node
# and npm.
#
# Usage: packaging/windows/build-installer.sh [<version>]
#   <version>          installer version (default: app/src-tauri/tauri.conf.json)
#   SKIP_NOTICES=1     do not check packaging/windows/THIRD_PARTY_LICENSES.txt
#
# Output: target/windows-installer/Audivane DSP_<version>_x64-setup.exe
set -euo pipefail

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
need makensis "install NSIS, e.g. apt-get install nsis"
need cargo-xwin "see the README"
need clang-cl "LLVM 19 tools on PATH; see the README"
need npm "Node and npm"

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
lic=$stage/licenses
cp LICENSE "$lic/LICENSE.txt"
cp packaging/windows/THIRD_PARTY_LICENSES.txt "$lic/THIRD_PARTY_LICENSES.txt"
cp app/src/assets/fonts/OFL-IBM-Plex.txt app/src/assets/fonts/OFL-Geist.txt "$lic/"
cp docs/font-licensing.md "$lic/font-licensing.md"
cp app/src/assets/targets/SOURCES.md "$lic/targets-SOURCES.md"
cp app/src/assets/research-targets/SOURCES.md "$lic/research-targets-SOURCES.md"
cp docs/control-plane.md "$stage/docs/control-plane.md"

log "app and installer (Tauri NSIS)"
configs=(--config ../packaging/windows/tauri.installer.json)
if [ -n "${1:-}" ]; then
  configs+=(--config "{\"version\":\"$1\"}")
fi
# Signing (later): set bundle.windows.signCommand (e.g. an Azure Trusted
# Signing or osslsigncode wrapper taking %1). Tauri then signs the app, the
# bin\ executables, the uninstaller and the installer.
(cd app && npx tauri build --runner cargo-xwin --target "$triple" --bundles nsis \
  "${configs[@]}" -- --profile release-ui --locked)

setup=$(find "$target/$triple/release-ui/bundle/nsis" -maxdepth 1 -name '*-setup.exe' -newer "$stage/bin/avdsp.exe" | head -1)
[ -n "$setup" ] || { echo "error: no installer under $target/$triple/release-ui/bundle/nsis" >&2; exit 1; }
cp "$setup" "$out/"
log "built $out/$(basename "$setup")"
