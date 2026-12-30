#!/usr/bin/env bash
# shellcheck shell=bash
#
# Regression tests for packaging/release/release.sh: Arch and full builds,
# input checks, the Windows build from the exported snapshot, SHA256SUMS and
# stale outputs across reruns. Runs release.sh in a throwaway Git repository
# where every builder (baseline.sh, package.sh, appimage.sh, archroot.sh,
# build-installer.sh) is a stub that writes small fake files. Needs git,
# rsync, node and python3; builds nothing real.
#
# Usage: packaging/release/tests/release-test.sh
set -euo pipefail

script=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/release.sh
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
repo=$tmp/repo
log=$tmp/calls.log
out=$repo/dist/release/1.2.3
export STUB_OUT=$out STUB_LOG=$log AUDIVANE_UBUNTU_ROOT=$tmp/ubuntu-root
unset AUDIVANE_CODEC_BIN ARCH_ONLY ARCH_DEV SKIP_TESTS AUDIVANE_STEMS_BUNDLE AUDIVANE_WITH_STEMS
unset CARGO_TARGET_DIR AUDIVANE_WINDOWS_HELPER AUDIVANE_SIGNER

failures=0 current=
fail() { printf '  FAIL %s: %s\n' "$current" "$*"; failures=$((failures + 1)); }
check() { # check <description> <command...>
  local what=$1; shift
  "$@" || fail "$what"
}
exists() { [ -e "$1" ]; }
absent() { [ ! -e "$1" ]; }
called() { grep -q -- "$1" "$log"; }
not_called() { ! grep -q -- "$1" "$log"; }
sums_are() { # sums_are <file>...: SHA256SUMS lists exactly these and verifies
  [ -f "$out/SHA256SUMS" ] || return 1
  [ "$(awk '{print $2}' "$out/SHA256SUMS" | sort)" = "$(printf '%s\n' "$@" | sort)" ] || return 1
  (cd "$out" && sha256sum --quiet -c SHA256SUMS)
}
contains() { grep -q -- "$2" "$1"; }

# Runs release.sh with the given arguments; status in $status, output in $tmp/out.log.
run() {
  : > "$log"
  status=0
  (cd "$repo" && "$repo/packaging/release/release.sh" "$@") > "$tmp/out.log" 2>&1 || status=$?
}
begin() { current=$1; printf '%s\n' "$1"; }

write() { mkdir -p "$(dirname "$1")"; cat > "$1"; }
stub() { write "$1"; chmod +x "$1"; }

# The fixture repository.
mkdir -p "$repo"
git -C "$repo" init -q
git -C "$repo" config user.email test@example.invalid
git -C "$repo" config user.name test
write "$repo/Cargo.toml" <<'EOF'
[workspace]
members = []

[workspace.package]
version = "1.2.3"
EOF
write "$repo/app/src-tauri/tauri.conf.json" <<'EOF'
{ "productName": "Audivane DSP", "version": "1.2.3" }
EOF
echo '// stub' | write "$repo/tools/check-subset-fonts.mjs"
echo '// stub' | write "$repo/tools/third-party-notices.mjs"
echo /dist/ | write "$repo/.gitignore"
echo /target/ >> "$repo/.gitignore"
mkdir -p "$repo/packaging/release"
cp "$script" "$repo/packaging/release/release.sh"

stub "$repo/packaging/release/baseline.sh" <<'EOF'
#!/usr/bin/env bash
set -eu
echo "baseline $*" >> "$STUB_LOG"
if [ "$1" = build ]; then
  echo "build arch=${ARCH_ONLY:-0} dev=${ARCH_DEV:-0} skip=${SKIP_TESTS:-0} stems=${AUDIVANE_WITH_STEMS:-0}" >> "$STUB_LOG"
  mkdir -p "$3"; echo "1s  stub" > "$3/timings.txt"
  cp "$2/REVISION" "$3/REVISION"
fi
EOF
stub "$repo/packaging/release/package.sh" <<'EOF'
#!/usr/bin/env bash
set -eu
echo "package $*" >> "$STUB_LOG"
if [ -n "${AUDIVANE_CODEC_BIN:-}" ]; then
  mkdir -p "$1/root/usr/lib/audivane-dsp"
  cp -rT "$AUDIVANE_CODEC_BIN" "$1/root/usr/lib/audivane-dsp/codecs"
fi
mkdir -p "$2"
if [ "${ARCH_ONLY:-0}" = 1 ]; then
  cp "$1/REVISION" "$2/audivane-dsp-$3-1-x86_64.pkg.tar.zst"
  exit 0
fi
pkg=audivane-dsp
if [[ ${AUDIVANE_MINIMAL:-0} == 1 ]]; then pkg=audivane-dsp-minimal; fi
for f in "${pkg}_$3-1_amd64.deb" "$pkg-$3-1.x86_64.rpm" "$pkg-$3-1-x86_64.pkg.tar.zst"; do
  cp "$1/REVISION" "$2/$f"
done
(cd "$2" && sha256sum -- *.deb *.rpm *.pkg.tar.zst > SHA256SUMS)
EOF
stub "$repo/packaging/release/appimage.sh" <<'EOF'
#!/usr/bin/env bash
set -eu
echo "appimage $*" >> "$STUB_LOG"
f=$2/Audivane-DSP-$3-x86_64.AppImage
printf '#!/bin/sh\n# %s\necho "stub $*"\n' "$(cat "$1/REVISION")" > "$f"
chmod +x "$f"
[ "${STUB_APPIMAGE_FAIL:-0}" = 0 ] || exit 1
(cd "$2" && sha256sum -- *.deb *.rpm *.pkg.tar.zst *.AppImage > SHA256SUMS)
EOF
stub "$repo/packaging/stems-bundle.sh" <<'EOF'
#!/usr/bin/env bash
set -eu
echo "bundle $*" >> "$STUB_LOG"
[ "$#" = 2 ] && [ "$1" = --verify ] && [ "$2" = "$AUDIVANE_STEMS_BUNDLE" ] || exit 1
[ -s "$2" ] || exit 1
sha256sum "$2" | cut -d' ' -f1
EOF
stub "$repo/packaging/release/stems.sh" <<'EOF'
#!/usr/bin/env bash
echo "stems $*" >> "$STUB_LOG"
EOF
stub "$repo/packaging/arch/archroot.sh" <<'EOF'
#!/usr/bin/env bash
echo "archroot $*" >> "$STUB_LOG"
echo "SMOKE ok"
EOF
# Builds a fake NSIS image tagged with the snapshot it ran from.
stub "$repo/packaging/windows/build-installer.sh" <<'EOF'
#!/usr/bin/env bash
set -eu
src=$(cd "$(dirname "$0")/../.." && pwd)
[ ! -e "$STUB_OUT/SHA256SUMS" ] || { echo "premature Linux checksums" >&2; exit 1; }
echo "build-installer src=$src target=${CARGO_TARGET_DIR:-} $*" >> "$STUB_LOG"
[ "${STUB_WIN_FAIL:-0}" = 0 ] || { echo "stub: Windows build failed" >&2; exit 1; }
mkdir -p "$src/target/windows-installer"
python3 -I - "$src/target/windows-installer/Audivane DSP_${STUB_WIN_VERSION:-$2}_x64-setup.exe" "$(cat "$src/REVISION")" "${STUB_WIN_BAD:-0}" <<'PY'
import struct, sys
image = bytearray(b"MZ" + b"\0" * 0x3e)
struct.pack_into("<I", image, 0x3c, 0x40)
image += b"PE\0\0" + b"\0" * 60
if sys.argv[3] == "0":
    image += b"\xef\xbe\xad\xdeNullsoftInst"
image += sys.argv[2].encode()
open(sys.argv[1], "wb").write(image)
PY
EOF
commit() { # commit <revision tag>
  echo "$1" > "$repo/REVISION"
  git -C "$repo" add -A
  git -C "$repo" commit -q -m "$1"
}
commit rev1
helper=$tmp/audivane-driver-setup.exe
printf 'MZ stub helper' > "$helper"
printf 'not an exe' > "$tmp/not-an-exe"

linux_files=(audivane-dsp_1.2.3-1_amd64.deb audivane-dsp-1.2.3-1.x86_64.rpm audivane-dsp-1.2.3-1-x86_64.pkg.tar.zst Audivane-DSP-1.2.3-x86_64.AppImage)
setup=Audivane-DSP-1.2.3-x64-setup.exe

begin "obsolete and unknown arguments fail before any build"
for args in --windows --windows-only --bogus; do
  AUDIVANE_WINDOWS_HELPER=$helper run "$args"
  [ "$status" = 2 ] || fail "$args: status $status, want 2"
  [ ! -s "$log" ] || fail "$args: a builder ran"
done
check "no output directory" absent "$repo/dist"

begin "Windows without a usable helper fails before any build"
run --release
check "status" [ "$status" = 1 ]
check "message" contains "$tmp/out.log" AUDIVANE_WINDOWS_HELPER
AUDIVANE_WINDOWS_HELPER=$tmp/missing.exe run --release
check "missing helper status" [ "$status" = 1 ]
AUDIVANE_WINDOWS_HELPER=$tmp/not-an-exe run --release
check "non-PE helper status" [ "$status" = 1 ]
check "no builder ran" [ ! -s "$log" ]
check "no output directory" absent "$repo/dist"

arch=$repo/dist/arch
begin "default: optimized Arch only"
run
check "status $status" [ "$status" = 0 ]
check "optimized baseline" called "^build arch=1 dev=0 skip=1 stems=0$"
check "Arch package" contains "$arch/${linux_files[2]}" rev1
check "no deb" absent "$arch/${linux_files[0]}"
check "no rpm" absent "$arch/${linux_files[1]}"
check "no AppImage" not_called appimage
check "no Windows build" not_called build-installer
check "no release" absent "$out"

begin "--fast: development Arch only"
run --fast
check "status $status" [ "$status" = 0 ]
check "development baseline" called "^build arch=0 dev=1 skip=1 stems=0$"
check "no release" absent "$out"

begin "--release: both platforms from one snapshot, one SHA256SUMS"
AUDIVANE_WINDOWS_HELPER=$helper run --release
check "status $status" [ "$status" = 0 ]
check "installer built from the exported snapshot with the Cargo version" \
  called "build-installer src=$repo/target/release-build/src target=$repo/target/release-build/windows-target $helper 1.2.3"
check "full baseline without stems" called "^build arch=0 dev=0 skip=0 stems=0$"
check "no bundle verification" not_called "^bundle "
check "Arch smoke" called "archroot smoke"
check "deb smoke" called "baseline deb-smoke"
check "Linux marker" contains "$out/.release-snapshot" "built linux"
check "Windows marker" contains "$out/.release-snapshot" "built windows"
check "installer" exists "$out/$setup"
check "installer from rev1" contains "$out/$setup" rev1
check "SHA256SUMS" sums_are "${linux_files[@]}" "$setup"
check "helper recorded" contains "$out/.release-snapshot" "windows-helper $(sha256sum "$helper" | cut -d' ' -f1)"
snapshot() { awk '$1 == "snapshot" {print $2}' "$out/.release-snapshot"; }
plain=$(snapshot)
begin "codec payload is complete and part of the release identity"
mkdir "$tmp/tools"
touch "$tmp/tools"/{ffmpeg,ffprobe,ldac_helper}
AUDIVANE_WINDOWS_HELPER=$helper AUDIVANE_CODEC_BIN="$tmp/tools" run --release --skip-smoke
check "incomplete tools refused" [ "$status" = 1 ]
check "no baseline" not_called baseline
echo codec > "$tmp/tools/libaudivane-codecs.so"
AUDIVANE_WINDOWS_HELPER=$helper AUDIVANE_CODEC_BIN="$tmp/tools" run --release --skip-smoke
check "status $status" [ "$status" = 0 ]
check "codec tools change snapshot" [ "$plain" != "$(snapshot)" ]
bundle="$tmp/dual stems.zip"

begin "invalid stem bundle fails before the baseline"
touch "$bundle"
AUDIVANE_WINDOWS_HELPER=$helper AUDIVANE_STEMS_BUNDLE=$bundle run --release
check "status $status" [ "$status" = 1 ]
check "verification" called "^bundle --verify $bundle$"
check "no baseline" not_called baseline
check "previous release intact" sums_are "${linux_files[@]}" "$setup"

begin "verified dual stem bundle enables baseline support and changes snapshot identity"
echo 'four + six' > "$bundle"
AUDIVANE_WINDOWS_HELPER=$helper AUDIVANE_STEMS_BUNDLE=$bundle run --release --skip-smoke
check "status $status" [ "$status" = 0 ]
check "verification" called "^bundle --verify $bundle$"
check "baseline with stems" called "^build arch=0 dev=0 skip=0 stems=1$"
check "staging" called "^stems "
check "no smoke" not_called smoke
bundled=$(snapshot)
check "bundle changes snapshot" [ "$plain" != "$bundled" ]
check "SHA256SUMS" sums_are "${linux_files[@]}" "$setup"

begin "Linux-only release: both editions share one updater manifest"
full_out=$out
out=$repo/dist/release-linux/1.2.3
AUDIVANE_STEMS_BUNDLE=$bundle run --linux-only
check "status $status" [ "$status" = 0 ]
check "no Windows build" not_called build-installer
check "both editions" sums_are "${linux_files[@]}" audivane-dsp-minimal_1.2.3-1_amd64.deb \
  audivane-dsp-minimal-1.2.3-1.x86_64.rpm audivane-dsp-minimal-1.2.3-1-x86_64.pkg.tar.zst
run --linux-only --skip-smoke
check "no bundle" sums_are "${linux_files[@]}"
check "no stale minimal" absent "$out/audivane-dsp-minimal_1.2.3-1_amd64.deb"
out=$full_out
check "existing release untouched" sums_are "${linux_files[@]}" "$setup"

begin "different verified identity at the same path changes snapshot"
echo 'updated four + six' > "$bundle"
AUDIVANE_WINDOWS_HELPER=$helper AUDIVANE_STEMS_BUNDLE=$bundle run --release --skip-smoke
check "status $status" [ "$status" = 0 ]
check "new identity" [ "$(snapshot)" != "$bundled" ]

begin "quick Arch build stages stems and leaves the release intact"
commit rev2
AUDIVANE_STEMS_BUNDLE=$bundle run
check "status $status" [ "$status" = 0 ]
check "baseline with stems" called "^build arch=1 dev=0 skip=1 stems=1$"
check "staging" called "^stems "
check "quick bundle verification" called "^bundle --verify $bundle$"
check "new Arch package" contains "$arch/${linux_files[2]}" rev2
check "old installer" contains "$out/$setup" rev1
check "SHA256SUMS" sums_are "${linux_files[@]}" "$setup"

begin "--worktree: uncommitted changes form a new snapshot"
echo rev2-dirty > "$repo/REVISION"
AUDIVANE_WINDOWS_HELPER=$helper run --release --worktree
check "status $status" [ "$status" = 0 ]
for f in "${linux_files[@]}" "$setup"; do
  check "$f from the working tree" contains "$out/$f" rev2-dirty
done
check "SHA256SUMS" sums_are "${linux_files[@]}" "$setup"
git -C "$repo" checkout -q -- REVISION

begin "Windows build failure: nonzero, no SHA256SUMS, no installer"
AUDIVANE_WINDOWS_HELPER=$helper STUB_WIN_FAIL=1 run --release --skip-smoke
check "status $status" [ "$status" != 0 ]
check "no SHA256SUMS" absent "$out/SHA256SUMS"
check "no installer" absent "$out/$setup"
check "Linux not recorded as built" eval '! grep -q "built" "$out/.release-snapshot"'

begin "Linux rebuild failure after a successful release: nothing published"
AUDIVANE_WINDOWS_HELPER=$helper run --release --skip-smoke
check "good release" [ "$status" = 0 ]
AUDIVANE_WINDOWS_HELPER=$helper STUB_APPIMAGE_FAIL=1 run --release --skip-smoke
check "status $status" [ "$status" != 0 ]
check "no SHA256SUMS" absent "$out/SHA256SUMS"
check "no Windows build" not_called build-installer
check "Linux no longer recorded as built" eval '! grep -q "built linux" "$out/.release-snapshot"'
check "no stale installer" absent "$out/$setup"

begin "installer with another version or no NSIS data is rejected"
AUDIVANE_WINDOWS_HELPER=$helper STUB_WIN_VERSION=9.9.9 run --release
check "wrong version status $status" [ "$status" = 1 ]
check "no installer" absent "$out/$setup"
check "no SHA256SUMS" absent "$out/SHA256SUMS"
AUDIVANE_WINDOWS_HELPER=$helper STUB_WIN_BAD=1 run --release
check "no NSIS data status $status" [ "$status" = 1 ]
check "no installer" absent "$out/$setup"
check "no SHA256SUMS" absent "$out/SHA256SUMS"

begin "app and Cargo versions must agree for Windows"
write "$repo/app/src-tauri/tauri.conf.json" <<'EOF'
{ "productName": "Audivane DSP", "version": "1.2.4" }
EOF
commit rev4
AUDIVANE_WINDOWS_HELPER=$helper run --release
check "status $status" [ "$status" = 1 ]
check "message" contains "$tmp/out.log" "version mismatch"
check "no Windows build" not_called build-installer

echo
if [ "$failures" = 0 ]; then
  echo "release.sh: all tests passed"
else
  echo "release.sh: $failures failed check(s); last output:"
  sed 's/^/  | /' "$tmp/out.log"
  exit 1
fi
