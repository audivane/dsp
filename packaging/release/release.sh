#!/usr/bin/env bash
# shellcheck shell=bash
#
# Build an optimized Arch package in dist/arch by default.
# --fast builds a quick local Arch package (no LTO, unoptimized UI/web).
# --release builds Linux packages and the Windows installer from one
# snapshot into dist/release/<version>/ and does not publish anything.
#
# --linux-only stages Linux packages in dist/release-linux/<version>/ and
# writes one updater manifest. AUDIVANE_STEMS_BUNDLE adds a separate
# minimal edition built with import support but without bundled weights.
#
# Usage: packaging/release/release.sh [--release | --linux-only] [--fast] [--worktree] [--clean] [--skip-smoke]
#   --fast          quick local Arch build (no LTO, unoptimized UI/web)
#   --worktree      build the working tree, uncommitted changes included
#   --clean         drop the cached cargo target dirs first (a cold build)
#   --skip-smoke    skip the Linux install tests (Arch root, Ubuntu root,
#                   AppImage)
#
# Environment:
#   AUDIVANE_WINDOWS_HELPER  the driver helper (audivane-driver-setup.exe from
#                            packaging/windows/build-driver-helper.ps1 on
#                            Windows); required with --release
#   AUDIVANE_STEMS_BUNDLE    the stem model archive (.zip) or unpacked folder
#                            to ship in every package (verified against its
#                            SHA256SUMS, whose hash is pinned in
#                            packaging/stems-bundle.sha256); unset: packages
#                            without it
#   AUDIVANE_STEMS_BUNDLE_SUMS  trusted SHA256SUMS hash for a flat bundle only
#   AUDIVANE_UBUNTU_ROOT     baseline cache dir (see baseline.sh)
#   CARGO_TARGET_DIR         Windows cargo target dir (default
#                            target/release-build/windows-target)
#   The Windows build needs its toolchain set up as in packaging/windows/README.md
#   (cargo-xwin, LLVM 19, NSIS 3.13 with NSISDIR); AUDIVANE_SIGNER signs it.
#
# Full releases record their source in .release-snapshot and write
# SHA256SUMS after all selected steps pass. The Windows installer still needs the manual install, upgrade and
# uninstall check on Windows hardware (packaging/windows/README.md).
set -euo pipefail

usage() {
  awk 'NR > 2 && /^set -euo/ { exit } NR > 2' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
  exit "${1:-2}"
}
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

repo=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
here=$repo/packaging/release
linux_only=0 quick=1 fast=0 worktree=0 clean=0 smoke=1
for arg in "$@"; do
  case $arg in
    --worktree) worktree=1 ;;
    --clean) clean=1 ;;
    --skip-smoke) smoke=0 ;;
    --fast) fast=1 ;;
    --release) quick=0 ;;
    --linux-only) quick=0; linux_only=1 ;;
    -h | --help) usage 0 ;;
    *) echo "error: unknown argument: $arg" >&2; usage ;;
  esac
done
helper=
if [ "$quick" = 0 ] && [ "$linux_only" = 0 ]; then
  [ -n "${AUDIVANE_WINDOWS_HELPER:-}" ] \
    || die "--release needs AUDIVANE_WINDOWS_HELPER=<audivane-driver-setup.exe> (built on Windows)"
  helper=$(realpath -e -- "$AUDIVANE_WINDOWS_HELPER" 2>/dev/null) \
    || die "AUDIVANE_WINDOWS_HELPER: no such file: $AUDIVANE_WINDOWS_HELPER"
  [ -f "$helper" ] && [ -s "$helper" ] && [ "$(head -c2 -- "$helper")" = MZ ] \
    || die "AUDIVANE_WINDOWS_HELPER is not a Windows executable: $helper"
  for tool in python3 sha256sum; do
    command -v "$tool" >/dev/null || die "$tool not found (needed for the Windows build)"
  done
fi

codecs_id=none
if [ -n "${AUDIVANE_CODEC_BIN:-}" ]; then
  AUDIVANE_CODEC_BIN=$(realpath -e -- "$AUDIVANE_CODEC_BIN") || die "codec directory missing"
  export AUDIVANE_CODEC_BIN
  codec_identity() {
    (cd "$AUDIVANE_CODEC_BIN" && sha256sum ffmpeg ffprobe ldac_helper libaudivane-codecs.so) |
      sha256sum | cut -d' ' -f1
  }
  codecs_id=$(codec_identity) || die "incomplete codec tool set"
fi

stems_id=none
# Only pass a feature switch into the isolated builder. The host verifies
# and stages the model files outside the baseline root.
export AUDIVANE_WITH_STEMS=0
if [ -n "${AUDIVANE_STEMS_BUNDLE:-}" ]; then
  AUDIVANE_STEMS_BUNDLE=$(realpath -e -- "$AUDIVANE_STEMS_BUNDLE" 2>/dev/null) \
    || die "AUDIVANE_STEMS_BUNDLE: no such file or folder"
  export AUDIVANE_STEMS_BUNDLE AUDIVANE_WITH_STEMS=1
  # Verified against the pinned hash before anything builds.
  stems_id=$("$repo/packaging/stems-bundle.sh" --verify "$AUDIVANE_STEMS_BUNDLE") \
    || die "AUDIVANE_STEMS_BUNDLE is not the expected stem model"
  echo "bundling the stem model ${stems_id:0:16}"
else
  echo "note: AUDIVANE_STEMS_BUNDLE is not set: packages without the bundled stem model"
fi

work=$repo/target/release-build
if [ "$linux_only" = 1 ]; then work=$repo/target/linux-release-build; fi
cache=${AUDIVANE_UBUNTU_ROOT:-$HOME/.cache/audivane-ubuntu-root}
win_target=$(realpath -m -- "${CARGO_TARGET_DIR:-$work/windows-target}")
mkdir -p "$work"
exec 9>"$work/build.lock"
flock -n 9 || die "another release build is using $work"

t_all=$(date +%s)
summary=()
step() { _t=$(date +%s); printf '\n######## %s\n' "$1"; _s=$1; }
done_step() { summary+=("$(printf '%5ss  %s' "$(( $(date +%s) - _t ))" "$_s")"); }

if [ "$quick" = 0 ]; then
step "license records (fonts, third-party notices)"
node "$repo/tools/check-subset-fonts.mjs"
# The Windows notices are checked by build-installer.sh.
node "$repo/tools/third-party-notices.mjs" --check
done_step
fi

if [ $worktree = 1 ]; then
  source_desc="working tree on $(git -C "$repo" rev-parse HEAD)"
else
  source_desc="commit $(git -C "$repo" rev-parse HEAD)"
fi
step "export source ($source_desc)"
if [ $worktree = 0 ] && [ -n "$(git -C "$repo" status --porcelain --untracked-files=no)" ]; then
  echo "warning: uncommitted changes are NOT included (use --worktree to include them)" >&2
fi
export_dir=$work/src
if [ "$quick" = 1 ] || [ "$linux_only" = 1 ]; then export_dir=$work/incoming; fi
rm -rf "$export_dir"; mkdir -p "$export_dir"
if [ $worktree = 1 ]; then
  git -C "$repo" ls-files -co --exclude-standard -z | (cd "$repo" && tar --null -T - -cf -) | tar -xf - -C "$export_dir"
else
  git -C "$repo" archive HEAD | tar -xf - -C "$export_dir"
fi
if [ "$quick" = 1 ] || [ "$linux_only" = 1 ]; then
  # Keep timestamps for unchanged inputs across Git commits so Cargo only
  # rebuilds affected crates. The source tree here is private to the build.
  if [ "$clean" = 1 ]; then rm -rf "$work/src"; fi
  mkdir -p "$work/src"
  excludes=()
  if [ "$quick" = 1 ]; then excludes=(--exclude=/app/node_modules/ --exclude=/app/dist/); fi
  rsync -rlpc --delete "${excludes[@]}" "$export_dir/" "$work/src/"
fi
if [ "$quick" = 1 ]; then
  version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' "$work/src/Cargo.toml")
  "$here/baseline.sh" setup
  if [ "$fast" = 1 ]; then
    if [ "$clean" = 1 ]; then rm -rf "$cache/cache/target/arch-dev"; fi
    ARCH_DEV=1 SKIP_TESTS=1 "$here/baseline.sh" build "$work/src" "$work/stage"
  else
    if [ "$clean" = 1 ]; then rm -rf "$cache/cache/target"; fi
    ARCH_ONLY=1 SKIP_TESTS=1 "$here/baseline.sh" build "$work/src" "$work/stage"
  fi
  if [ -n "${AUDIVANE_STEMS_BUNDLE:-}" ]; then "$here/stems.sh" "$work/stage"; fi
  ARCH_ONLY=1 "$here/package.sh" "$work/stage" "$repo/dist/arch" "$version"
  exit 0
fi
# The snapshot's identity: its content, file modes included.
snapshot=$(cd "$work/src" && tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf - . | sha256sum | cut -d' ' -f1)
# The bundled stem model is part of the release's identity.
[ "$stems_id" = none ] || snapshot=$(printf '%s stems %s' "$snapshot" "$stems_id" | sha256sum | cut -d' ' -f1)
[ "$codecs_id" = none ] || snapshot=$(printf '%s codecs %s' "$snapshot" "$codecs_id" | sha256sum | cut -d' ' -f1)
echo "snapshot $snapshot"
done_step

# Versions come from the snapshot, not the checkout.
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' "$work/src/Cargo.toml")
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][a-zA-Z0-9.+-]+)?$ ]] || die "invalid workspace version"
app_version=$(node -p 'require(process.argv[1]).version' "$work/src/app/src-tauri/tauri.conf.json")
[ "$app_version" = "$version" ] \
  || die "version mismatch: Cargo.toml has $version, app/src-tauri/tauri.conf.json has $app_version"
if [ "$linux_only" = 1 ]; then
  out=$repo/dist/release-linux/$version
else
  [ -x "$work/src/packaging/windows/build-installer.sh" ] \
    || die "the snapshot has no packaging/windows/build-installer.sh"
  out=$repo/dist/release/$version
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

mkdir -p "$out"
completed=0
trap '[ $completed = 1 ] || rm -f "$out/SHA256SUMS" "$out/SHA256SUMS.tmp"' EXIT
rm -f -- "$out/SHA256SUMS" "$out"/*.deb "$out"/*.rpm "$out"/*.pkg.tar.zst "$out"/*.AppImage "$out"/*-setup.exe
printf 'snapshot %s\nsource %s\n' "$snapshot" "$source_desc" > "$marker.tmp"
mv "$marker.tmp" "$marker"

step "baseline root (Ubuntu 24.04)"
"$here/baseline.sh" setup
[ $clean = 1 ] && rm -rf "$cache/cache/target"
done_step

step "compile on the baseline"
"$here/baseline.sh" build "$work/src" "$work/stage"
done_step

# Both editions include the importer. Only the full edition carries weights.
minimal_files=()
if [ "$linux_only" = 1 ] && [ "$stems_id" != none ]; then
  step "minimal packages"
  minimal_files=("audivane-dsp-minimal_${version}-1_amd64.deb"
                 "audivane-dsp-minimal-$version-1.x86_64.rpm"
                 "audivane-dsp-minimal-$version-1-x86_64.pkg.tar.zst")
  rm -rf -- "$work/minimal-packages"
  AUDIVANE_MINIMAL=1 "$here/package.sh" "$work/stage" "$work/minimal-packages" "$version"
  for asset in "${minimal_files[@]}"; do
    mv -- "$work/minimal-packages/$asset" "$out/$asset"
  done
  done_step
fi

step "bundled stem model"
"$here/stems.sh" "$work/stage"
done_step

# The standalone builders also write Linux-only manifests for CI. Keep
# those private until the selected checks have completed.
linux_stage=$work/linux-packages
rm -rf -- "$linux_stage"
mkdir -p "$linux_stage"
step "package .deb .rpm .pkg.tar.zst"
AUDIVANE_MINIMAL=0 "$here/package.sh" "$work/stage" "$linux_stage" "$version"
if [ "$codecs_id" != none ]; then
  AUDIVANE_CODEC_BIN="$work/stage/root/usr/lib/audivane-dsp/codecs" codec_identity | grep -Fxq "$codecs_id" || die "codec binaries changed during the build"
fi
done_step

step "AppImage"
"$here/appimage.sh" "$work/stage" "$linux_stage" "$version"
for asset in "${linux_files[@]}"; do
  mv -- "$linux_stage/$asset" "$out/$asset"
done
done_step

if [ "$linux_only" = 1 ]; then
  windows_files=()
else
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

if [ $smoke = 1 ]; then
  # Installed twice: the second install runs the upgrade scriptlet (on a
  # reinstall too), which must not fail without systemd.
  step "smoke: Arch package in the Arch root (install, then upgrade)"
  pkg=$out/${linux_files[2]}
  "$repo/packaging/arch/archroot.sh" smoke "$pkg" "$pkg" 2>&1 | grep -E '^(==>|SMOKE|    )' | tail -8
  done_step
  step "smoke: .deb in a copy of the Ubuntu 24.04 root (install, then upgrade)"
  deb=$out/${linux_files[0]}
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

step "SHA256SUMS"
files=("${linux_files[@]}" "${minimal_files[@]}" "${windows_files[@]}")
(cd "$out" && sha256sum -- "${files[@]}" > SHA256SUMS.tmp && mv SHA256SUMS.tmp SHA256SUMS)
sed 's/^/  /' "$out/SHA256SUMS"
done_step
completed=1

printf '\n######## done in %ss\n' "$(( $(date +%s) - t_all ))"
printf '%s\n' "${summary[@]}"
echo "compile stages (inside the root):"
sed 's/^/  /' "$work/stage/timings.txt"
[ "$linux_only" = 1 ] || echo "manual: install, upgrade and uninstall $setup_name on Windows hardware (packaging/windows/README.md)"
echo "source: $source_desc (snapshot ${snapshot:0:16})"
echo "artifacts: $out"
