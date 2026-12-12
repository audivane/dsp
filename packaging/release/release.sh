#!/usr/bin/env bash
# shellcheck shell=bash
#
# Local release build into dist/release/<version>/, from one exported source
# snapshot (the committed tree, or the working tree with --worktree):
#   Linux (default)  .deb, .rpm, Arch package and AppImage, compiled on the
#                    Ubuntu 24.04 baseline (see baseline.sh), then smoke-tested
#   Windows          Audivane-DSP-<version>-x64-setup.exe, built on this host
#                    by packaging/windows/build-installer.sh from the same
#                    snapshot, then checked statically
# plus one SHA256SUMS over every release file in the directory.
#
# Usage: packaging/release/release.sh [--windows | --windows-only] [--worktree]
#                                     [--clean] [--skip-smoke] [--fast]
#   --windows       Linux packages and the Windows installer
#   --windows-only  the Windows installer only (no Ubuntu baseline); Linux
#                   files already there from the same snapshot are kept
#   --worktree      build the working tree, uncommitted changes included
#   --clean         drop the cached cargo target dirs first (a cold build)
#   --skip-smoke    skip the Linux install tests (Arch root, Ubuntu root,
#                   AppImage)
#   --fast          Linux test packages: the engine with thin LTO and 16
#                   codegen units instead of fat LTO and one (a much shorter
#                   link, slightly slower code), in dist/release/<version>-fast/;
#                   not with the Windows installer
#
# Environment:
#   AUDIVANE_WINDOWS_HELPER  the driver helper (audivane-driver-setup.exe from
#                            packaging/windows/build-driver-helper.ps1 on
#                            Windows); required with --windows and --windows-only
#   AUDIVANE_UBUNTU_ROOT     baseline cache dir (see baseline.sh)
#   CARGO_TARGET_DIR         Windows cargo target dir (default
#                            target/release-build/windows-target)
#   The Windows build needs its toolchain set up as in packaging/windows/README.md
#   (cargo-xwin, LLVM 19, NSIS 3.13 with NSISDIR); AUDIVANE_SIGNER signs it.
#
# Every output records its source snapshot in .release-snapshot. A run for
# another snapshot first deletes every earlier release file, so the directory
# never mixes revisions; a run for the same snapshot replaces only what it
# builds. SHA256SUMS is written last and only when every selected step
# passed. The Windows installer still needs the manual install, upgrade and
# uninstall check on Windows hardware (packaging/windows/README.md).
set -euo pipefail

usage() {
  awk 'NR > 2 && /^set -euo/ { exit } NR > 2' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
  exit "${1:-2}"
}
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

repo=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
here=$repo/packaging/release
worktree=0 clean=0 smoke=1 fast=0 linux=1 windows=0 platform=
for arg in "$@"; do
  case $arg in
    --worktree) worktree=1 ;;
    --clean) clean=1 ;;
    --skip-smoke) smoke=0 ;;
    --fast) fast=1 ;;
    --windows | --windows-only)
      [ -z "$platform" ] || [ "$platform" = "$arg" ] \
        || { echo "error: --windows and --windows-only conflict" >&2; exit 2; }
      platform=$arg windows=1
      [ "$arg" = --windows ] || linux=0
      ;;
    -h | --help) usage 0 ;;
    *) echo "error: unknown argument: $arg" >&2; usage ;;
  esac
done
if [ $windows = 1 ] && [ $fast = 1 ]; then
  echo "error: --fast builds Linux test packages only; it conflicts with $platform" >&2
  exit 2
fi

# Check every input before building anything.
helper=
if [ $windows = 1 ]; then
  [ -n "${AUDIVANE_WINDOWS_HELPER:-}" ] \
    || die "$platform needs AUDIVANE_WINDOWS_HELPER=<audivane-driver-setup.exe> (built on Windows)"
  helper=$(realpath -e -- "$AUDIVANE_WINDOWS_HELPER" 2>/dev/null) \
    || die "AUDIVANE_WINDOWS_HELPER: no such file: $AUDIVANE_WINDOWS_HELPER"
  [ -f "$helper" ] && [ -s "$helper" ] && [ "$(head -c2 -- "$helper")" = MZ ] \
    || die "AUDIVANE_WINDOWS_HELPER is not a Windows executable: $helper"
  for tool in python3 sha256sum; do
    command -v "$tool" >/dev/null || die "$tool not found (needed for the Windows build)"
  done
fi

work=$repo/target/release-build
cache=${AUDIVANE_UBUNTU_ROOT:-$HOME/.cache/audivane-ubuntu-root}
win_target=$(realpath -m -- "${CARGO_TARGET_DIR:-$work/windows-target}")
mkdir -p "$work"
exec 9>"$work/build.lock"
flock -n 9 || die "another release build is using $work"

t_all=$(date +%s)
summary=()
step() { _t=$(date +%s); printf '\n######## %s\n' "$1"; _s=$1; }
done_step() { summary+=("$(printf '%5ss  %s' "$(( $(date +%s) - _t ))" "$_s")"); }

step "license records (fonts$([ $linux = 1 ] && echo ', third-party notices'))"
node "$repo/tools/check-subset-fonts.mjs"
# The Windows notices are checked by build-installer.sh.
[ $linux = 0 ] || node "$repo/tools/third-party-notices.mjs" --check
done_step

if [ $worktree = 1 ]; then
  source_desc="working tree on $(git -C "$repo" rev-parse HEAD)"
else
  source_desc="commit $(git -C "$repo" rev-parse HEAD)"
fi
step "export source ($source_desc)"
if [ $worktree = 0 ] && [ -n "$(git -C "$repo" status --porcelain --untracked-files=no)" ]; then
  echo "warning: uncommitted changes are NOT included (use --worktree to include them)" >&2
fi
rm -rf "$work/src"; mkdir -p "$work/src"
if [ $worktree = 1 ]; then
  git -C "$repo" ls-files -co --exclude-standard -z | (cd "$repo" && tar --null -T - -cf -) | tar -xf - -C "$work/src"
else
  git -C "$repo" archive HEAD | tar -xf - -C "$work/src"
fi
# The snapshot's identity: its content, file modes included.
snapshot=$(cd "$work/src" && tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf - . | sha256sum | cut -d' ' -f1)
echo "snapshot $snapshot"
done_step

# Versions come from the snapshot, not the checkout.
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' "$work/src/Cargo.toml")
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][a-zA-Z0-9.+-]+)?$ ]] || die "invalid workspace version"
if [ $windows = 1 ]; then
  app_version=$(node -p 'require(process.argv[1]).version' "$work/src/app/src-tauri/tauri.conf.json")
  [ "$app_version" = "$version" ] \
    || die "version mismatch: Cargo.toml has $version, app/src-tauri/tauri.conf.json has $app_version"
  [ -x "$work/src/packaging/windows/build-installer.sh" ] \
    || die "the snapshot has no packaging/windows/build-installer.sh"
fi
out=$repo/dist/release/$version
if [ $fast = 1 ]; then
  out=$out-fast
fi
setup_name=Audivane-DSP-$version-x64-setup.exe

# Only the release's exact asset names belong in its checksum manifest.
linux_files=("audivane-dsp_${version}-1_amd64.deb" "audivane-dsp-$version-1.x86_64.rpm"
             "audivane-dsp-$version-1-x86_64.pkg.tar.zst" "Audivane-DSP-$version-x86_64.AppImage")
windows_files=("$setup_name")
marker=$out/.release-snapshot
mark() { # mark <line>: append to the marker atomically
  { cat "$marker"; printf '%s\n' "$1"; } > "$marker.tmp"
  mv "$marker.tmp" "$marker"
}

# Keep earlier files only when they come from this snapshot, finished, and
# this run does not rebuild them.
mkdir -p "$out"
completed=0
trap '[ $completed = 1 ] || rm -f "$out/SHA256SUMS" "$out/SHA256SUMS.tmp"' EXIT
rm -f "$out/SHA256SUMS"
keep=()
if [ "$(sed -n 's/^snapshot //p' "$marker" 2>/dev/null)" = "$snapshot" ]; then
  [ $linux = 1 ] || ! grep -qx 'built linux' "$marker" || keep+=(linux)
  [ $windows = 1 ] || ! grep -qx 'built windows' "$marker" || keep+=(windows)
fi
for kind in linux windows; do
  case " ${keep[*]} " in *" $kind "*) continue ;; esac
  if [ "$kind" = linux ]; then
    rm -f -- "$out"/*.deb "$out"/*.rpm "$out"/*.pkg.tar.zst "$out"/*.AppImage
  else
    rm -f -- "$out"/*-setup.exe
  fi
done
{
  printf 'snapshot %s\nsource %s\n' "$snapshot" "$source_desc"
  for kind in "${keep[@]}"; do
    printf 'built %s\n' "$kind"
    grep "^$kind-" "$marker" || true
  done
} > "$marker.tmp"
mv "$marker.tmp" "$marker"
[ ${#keep[@]} = 0 ] || echo "kept from this snapshot: ${keep[*]}"

if [ $linux = 1 ]; then
  step "baseline root (Ubuntu 24.04)"
  "$here/baseline.sh" setup
  [ $clean = 1 ] && rm -rf "$cache/cache/target"
  done_step

  step "compile on the baseline"
  FAST=$fast "$here/baseline.sh" build "$work/src" "$work/stage"
  done_step

  # The standalone builders also write Linux-only manifests for CI. Keep
  # those private until we have checked both platforms.
  linux_stage=$work/linux-packages
  rm -rf -- "$linux_stage"
  mkdir -p "$linux_stage"
  step "package .deb .rpm .pkg.tar.zst"
  "$here/package.sh" "$work/stage" "$linux_stage" "$version"
  done_step

  step "AppImage"
  "$here/appimage.sh" "$work/stage" "$linux_stage" "$version"
  for asset in "${linux_files[@]}"; do
    mv -- "$linux_stage/$asset" "$out/$asset"
  done
  done_step
fi

if [ $windows = 1 ]; then
  helper_hash=$(sha256sum -- "$helper" | cut -d' ' -f1)
  step "Windows installer (helper ${helper_hash:0:16})"
  if [ $clean = 1 ] && [ -z "${CARGO_TARGET_DIR:-}" ]; then
    rm -rf "$win_target"
  fi
  SKIP_NOTICES=0 CARGO_TARGET_DIR=$win_target "$work/src/packaging/windows/build-installer.sh" "$helper" "$version"
  [ "$(sha256sum -- "$helper" | cut -d' ' -f1)" = "$helper_hash" ] || die "Windows helper changed during the build"
  built="$work/src/target/windows-installer/Audivane DSP_${version}_x64-setup.exe"
  [ -f "$built" ] || die "build-installer.sh did not produce $(basename "$built")"
  done_step

  step "Windows static checks"
  # An NSIS installer: a PE image carrying the Nullsoft data header.
  python3 -I - "$built" <<'PYCHECK'
import struct
import sys

image = open(sys.argv[1], "rb").read()
if image[:2] != b"MZ":
    sys.exit("not a PE image (no MZ header)")
header, = struct.unpack_from("<I", image, 0x3c)
if image[header:header + 4] != b"PE\0\0":
    sys.exit("not a PE image (no PE signature)")
if b"NullsoftInst" not in image:
    sys.exit("no NSIS installer data")
print(f"PE image, NSIS data, {len(image) // 1024} KiB")
PYCHECK
  cp -- "$built" "$out/$setup_name.tmp"
  mv -- "$out/$setup_name.tmp" "$out/$setup_name"
  mark "windows-helper $helper_hash"
  mark "built windows"
  done_step
fi

if [ $linux = 1 ]; then
  if [ $smoke = 1 ]; then
    # Installed twice: the second install runs the upgrade scriptlet (on a
    # reinstall too), which must not fail without systemd.
    step "smoke: Arch package in the Arch root (install, then upgrade)"
    pkg=$(ls "$out"/*.pkg.tar.zst)
    "$repo/packaging/arch/archroot.sh" smoke "$pkg" "$pkg" 2>&1 | grep -E '^(==>|SMOKE|    )' | tail -8
    done_step
    step "smoke: .deb in a copy of the Ubuntu 24.04 root (install, then upgrade)"
    deb=$(ls "$out"/*.deb)
    "$here/baseline.sh" deb-smoke "$deb" "$deb"
    done_step
    # Its binaries are the .deb's (same libraries): here only that it runs,
    # without FUSE, and reports its version.
    step "smoke: AppImage (runs, bundled CLI, setup status)"
    app=$(ls "$out"/*.AppImage)
    APPIMAGE_EXTRACT_AND_RUN=1 "$app" avdsp --version
    APPIMAGE_EXTRACT_AND_RUN=1 "$app" --status | sed -n '1p'
    done_step
  fi
  mark "built linux"
fi

step "SHA256SUMS"
files=()
if grep -qx 'built linux' "$marker"; then files+=("${linux_files[@]}"); fi
if grep -qx 'built windows' "$marker"; then files+=("${windows_files[@]}"); fi
[ ${#files[@]} -gt 0 ] || die "no release files in $out"
(cd "$out" && sha256sum -- "${files[@]}" > SHA256SUMS.tmp && mv SHA256SUMS.tmp SHA256SUMS)
sed 's/^/  /' "$out/SHA256SUMS"
done_step
completed=1

printf '\n######## done in %ss\n' "$(( $(date +%s) - t_all ))"
printf '%s\n' "${summary[@]}"
if [ $linux = 1 ]; then
  echo "compile stages (inside the root):"
  sed 's/^/  /' "$work/stage/timings.txt"
fi
[ $windows = 0 ] \
  || echo "manual: install, upgrade and uninstall $setup_name on Windows hardware (packaging/windows/README.md)"
echo "source: $source_desc (snapshot ${snapshot:0:16})"
echo "artifacts: $out"
