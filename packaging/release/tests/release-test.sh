#!/usr/bin/env bash
# shellcheck shell=bash
#
# Regression tests for packaging/release/release.sh: argument conflicts,
# input checks, the Windows build from the exported snapshot, SHA256SUMS and
# stale outputs across reruns. Runs release.sh in a throwaway Git repository
# where every builder (baseline.sh, package.sh, appimage.sh, archroot.sh,
# build-installer.sh) is a stub that writes small fake files. Needs git,
# node and python3; builds nothing real.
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
  mkdir -p "$3"; echo "1s  stub" > "$3/timings.txt"
  cp "$2/REVISION" "$3/REVISION"
fi
EOF
stub "$repo/packaging/release/package.sh" <<'EOF'
#!/usr/bin/env bash
set -eu
echo "package $*" >> "$STUB_LOG"
mkdir -p "$2"
for f in "audivane-dsp_$3-1_amd64.deb" "audivane-dsp-$3-1.x86_64.rpm" "audivane-dsp-$3-1-x86_64.pkg.tar.zst"; do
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

begin "conflicting and unknown arguments fail before any build"
for args in "--windows --windows-only" "--windows-only --windows" "--windows --fast" "--windows-only --fast" "--bogus"; do
  # shellcheck disable=SC2086
  AUDIVANE_WINDOWS_HELPER=$helper run $args
  [ "$status" = 2 ] || fail "$args: status $status, want 2"
  [ ! -s "$log" ] || fail "$args: a builder ran"
done
check "no output directory" absent "$repo/dist"

begin "Windows without a usable helper fails before any build"
run --windows
check "status" [ "$status" = 1 ]
check "message" contains "$tmp/out.log" AUDIVANE_WINDOWS_HELPER
AUDIVANE_WINDOWS_HELPER=$tmp/missing.exe run --windows-only
check "missing helper status" [ "$status" = 1 ]
AUDIVANE_WINDOWS_HELPER=$tmp/not-an-exe run --windows-only
check "non-PE helper status" [ "$status" = 1 ]
check "no builder ran" [ ! -s "$log" ]
check "no output directory" absent "$repo/dist"

begin "default: Linux only, unchanged"
run
check "status $status" [ "$status" = 0 ]
check "baseline build" called "baseline build"
check "smoke" called "baseline deb-smoke"
check "no Windows build" not_called build-installer
check "SHA256SUMS" sums_are "${linux_files[@]}"
check "marker" contains "$out/.release-snapshot" "built linux"

begin "--windows: both from one snapshot, one SHA256SUMS"
AUDIVANE_WINDOWS_HELPER=$helper run --windows
check "status $status" [ "$status" = 0 ]
check "installer built from the exported snapshot with the Cargo version" \
  called "build-installer src=$repo/target/release-build/src target=$repo/target/release-build/windows-target $helper 1.2.3"
check "Linux built" called "baseline build"
check "installer" exists "$out/$setup"
check "installer from rev1" contains "$out/$setup" rev1
check "SHA256SUMS" sums_are "${linux_files[@]}" "$setup"
check "helper recorded" contains "$out/.release-snapshot" "windows-helper $(sha256sum "$helper" | cut -d' ' -f1)"
cp "$out/${linux_files[0]}" "$tmp/deb-before"
touch -d @1000 "$out/${linux_files[0]}"

begin "--windows-only, same snapshot: no Ubuntu baseline, Linux files kept"
AUDIVANE_WINDOWS_HELPER=$helper run --windows-only --skip-smoke
check "status $status" [ "$status" = 0 ]
check "no baseline" not_called baseline
check "no Linux packaging" not_called "package "
check "Linux file untouched" [ "$(stat -c %Y "$out/${linux_files[0]}")" = 1000 ]
check "SHA256SUMS" sums_are "${linux_files[@]}" "$setup"
check "both kinds recorded" contains "$out/.release-snapshot" "built linux"

begin "default rerun, same snapshot: Windows installer kept"
run --skip-smoke
check "status $status" [ "$status" = 0 ]
check "no Windows build" not_called build-installer
check "SHA256SUMS" sums_are "${linux_files[@]}" "$setup"

begin "--windows-only, new commit: earlier Linux files removed"
commit rev2
AUDIVANE_WINDOWS_HELPER=$helper run --windows-only
check "status $status" [ "$status" = 0 ]
for f in "${linux_files[@]}"; do check "$f removed" absent "$out/$f"; done
check "installer from rev2" contains "$out/$setup" rev2
check "SHA256SUMS" sums_are "$setup"
check "no Linux recorded" eval '! grep -q "built linux" "$out/.release-snapshot"'

begin "default, new commit: earlier installer removed"
commit rev3
run --skip-smoke
check "status $status" [ "$status" = 0 ]
check "installer removed" absent "$out/$setup"
check "SHA256SUMS" sums_are "${linux_files[@]}"

begin "--worktree: uncommitted changes form a new snapshot"
echo rev3-dirty > "$repo/REVISION"
AUDIVANE_WINDOWS_HELPER=$helper run --windows-only --worktree
check "status $status" [ "$status" = 0 ]
check "installer from the working tree" contains "$out/$setup" rev3-dirty
check "Linux files from the committed tree removed" absent "$out/${linux_files[0]}"
check "SHA256SUMS" sums_are "$setup"
git -C "$repo" checkout -q -- REVISION

begin "Windows build failure: nonzero, no SHA256SUMS, no installer"
AUDIVANE_WINDOWS_HELPER=$helper STUB_WIN_FAIL=1 run --windows --skip-smoke
check "status $status" [ "$status" != 0 ]
check "no SHA256SUMS" absent "$out/SHA256SUMS"
check "no installer" absent "$out/$setup"
check "Linux not recorded as built" eval '! grep -q "built" "$out/.release-snapshot"'
AUDIVANE_WINDOWS_HELPER=$helper run --windows-only
check "a later --windows-only does not pick up the unrecorded Linux files" sums_are "$setup"

begin "Linux rebuild failure after a Windows request: nothing published"
run --skip-smoke
check "good Linux build" [ "$status" = 0 ]
AUDIVANE_WINDOWS_HELPER=$helper STUB_APPIMAGE_FAIL=1 run --windows --skip-smoke
check "status $status" [ "$status" != 0 ]
check "no SHA256SUMS" absent "$out/SHA256SUMS"
check "no Windows build" not_called build-installer
check "Linux no longer recorded as built" eval '! grep -q "built linux" "$out/.release-snapshot"'
AUDIVANE_WINDOWS_HELPER=$helper run --windows-only
check "a later --windows-only drops the partial Linux files" sums_are "$setup"

begin "installer with another version or no NSIS data is rejected"
AUDIVANE_WINDOWS_HELPER=$helper STUB_WIN_VERSION=9.9.9 run --windows-only
check "wrong version status $status" [ "$status" = 1 ]
check "no installer" absent "$out/$setup"
check "no SHA256SUMS" absent "$out/SHA256SUMS"
AUDIVANE_WINDOWS_HELPER=$helper STUB_WIN_BAD=1 run --windows-only
check "no NSIS data status $status" [ "$status" = 1 ]
check "no installer" absent "$out/$setup"
check "no SHA256SUMS" absent "$out/SHA256SUMS"

begin "app and Cargo versions must agree for Windows"
write "$repo/app/src-tauri/tauri.conf.json" <<'EOF'
{ "productName": "Audivane DSP", "version": "1.2.4" }
EOF
commit rev4
AUDIVANE_WINDOWS_HELPER=$helper run --windows-only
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
