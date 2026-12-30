#!/usr/bin/env bash
# shellcheck shell=bash
#
# Turn a staged tree from build.sh into .deb, .rpm and .pkg.tar.zst with nfpm
# (pinned, checksum-verified, downloaded once), plus SHA256SUMS.
#
# Usage: package.sh <stage-dir> <out-dir> <version>
set -euo pipefail

stage=$(cd "${1:?usage: package.sh <stage-dir> <out-dir> <version>}" && pwd)
out=${2:?usage: package.sh <stage-dir> <out-dir> <version>}
version=${3:?usage: package.sh <stage-dir> <out-dir> <version>}
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

NFPM_VERSION=2.48.0
NFPM_SHA=6d7f9a28b2f397934403950fcbba83f598b08d02edbe79a0815b3b4897341750
tools=${XDG_CACHE_HOME:-$HOME/.cache}/audivane-release-tools
nfpm=$tools/nfpm-$NFPM_VERSION/nfpm
if [ ! -x "$nfpm" ]; then
  mkdir -p "$(dirname "$nfpm")"
  tgz=$tools/nfpm_${NFPM_VERSION}_Linux_x86_64.tar.gz
  curl -fsSL --retry 3 -o "$tgz" \
    "https://github.com/goreleaser/nfpm/releases/download/v$NFPM_VERSION/nfpm_${NFPM_VERSION}_Linux_x86_64.tar.gz"
  printf '%s  %s\n' "$NFPM_SHA" "$tgz" | sha256sum -c --quiet -
  tar -xzf "$tgz" -C "$(dirname "$nfpm")" nfpm
fi

[ -d "$stage/root/usr/bin" ] || { echo "error: $stage/root has no staged binaries" >&2; exit 1; }
# Keep private media tools in the package. Unbundled developer builds
# can still use locally installed tools.
if [[ -n ${AUDIVANE_CODEC_BIN:-} ]]; then
  install -Dm644 "$AUDIVANE_CODEC_BIN/libaudivane-codecs.so" "$stage/root/usr/lib/audivane-dsp/codecs/libaudivane-codecs.so"
  for exe in ffmpeg ffprobe ldac_helper; do
    install -Dm755 "$AUDIVANE_CODEC_BIN/$exe" "$stage/root/usr/lib/audivane-dsp/codecs/$exe"
  done
fi
mkdir -p "$out"
out=$(cd "$out" && pwd)

# Runtime dependencies per distribution. Debian's library list comes from
# dpkg-shlibdeps (build.sh); the tray library is loaded at runtime, so it is
# listed explicitly everywhere, like the PipeWire session itself.
deb_libs=$(cat "$stage/deb-depends.txt" 2>/dev/null || true)
[ "${ARCH_ONLY:-0}" = 1 ] || [ "${ARCH_DEV:-0}" = 1 ] || [ -n "$deb_libs" ] || { echo "error: $stage/deb-depends.txt is missing or empty" >&2; exit 1; }
yaml_list() { tr ',' '\n' | sed 's/^ *//; s/ *$//; /^$/d; s/.*/      - "&"/'; }

# Scriptlets: the shared postinstall.sh plus one dispatch line per format
# (see the table at its top). Arch has a separate post_upgrade.
scripts=$stage/scripts
mkdir -p "$scripts"
for kind in deb rpm arch-install arch-upgrade; do
  { cat "$here/postinstall.sh"; printf '\naudivane_postinst %s "$@"\nexit 0\n' "$kind"; } > "$scripts/$kind.sh"
done
for kind in deb rpm arch-remove; do
  { cat "$here/postinstall.sh"; printf '\naudivane_prerm %s "$@"\nexit 0\n' "$kind"; } > "$scripts/prerm-$kind.sh"
done

# Reproducible timestamps: every entry gets the commit time (or now).
mtime=$(date -u -d "@${SOURCE_DATE_EPOCH:-$(git -C "$here" log -1 --format=%ct 2>/dev/null || date +%s)}" +%Y-%m-%dT%H:%M:%SZ)
# Files are listed one by one (no `type: tree`): nfpm's tree entries give
# Arch's .MTREE directory modes that pacman reports as permission mismatches.
pkg=audivane-dsp
variant= deb_provides= arch_provides=
if [[ ${AUDIVANE_MINIMAL:-0} == 1 ]]; then
  [[ ! -d $stage/root/usr/share/audivane-dsp/stems ]] || { echo "minimal package contains weights" >&2; exit 1; }
  pkg=audivane-dsp-minimal
  variant="provides: ['audivane-dsp = $version']
conflicts: [audivane-dsp]"
  deb_provides="provides: ['audivane-dsp (= $version)']"
  arch_provides="provides: ['audivane-dsp=$version']"
fi
config=$stage/nfpm.yaml
cat > "$config" <<EOF
name: $pkg
$variant
arch: amd64
platform: linux
version: "$version"
release: "1"
section: sound
priority: optional
maintainer: "Triet (@Triet1402)"
vendor: Audivane
homepage: https://audivane.app/dsp/
license: AGPL-3.0-only
description: |-
  System-wide EQ, upsampling and circuit modeling for PipeWire,
  bit-perfect when processing is off.
  A background engine that owns the DAC and drives PipeWire from its clock,
  plus a desktop app to control it.
mtime: "$mtime"
contents:
$(cd "$stage/root" && find usr -type f | sort | while read -r f; do
  printf '  - src: %s\n    dst: /%s\n    file_info:\n      mode: 0%s\n' "$stage/root/$f" "$f" "$(stat -c %a "$f")"
done)
scripts:
  postinstall: $scripts/deb.sh
  preremove: $scripts/prerm-deb.sh
overrides:
  deb:
    $deb_provides
    scripts:
      postinstall: $scripts/deb.sh
      preremove: $scripts/prerm-deb.sh
    depends:
$(printf '%s' "$deb_libs" | yaml_list)
      - "pipewire"
      - "wireplumber"
      - "dbus"
    recommends:
      - "rtkit"
      # pkexec runs the web gateway's firewall helper for the desktop app.
      - "pkexec"
  rpm:
    scripts:
      postinstall: $scripts/rpm.sh
      preremove: $scripts/prerm-rpm.sh
    depends:
      - "pipewire"
      - "wireplumber"
      - "pipewire-libs"
      - "alsa-lib"
      - "webkit2gtk4.1"
      - "gtk3"
      - "dbus"
      - "glibc >= 2.39"
    recommends:
      - "rtkit"
      - "polkit"
  archlinux:
    $arch_provides
    scripts:
      postinstall: $scripts/arch-install.sh
      preremove: $scripts/prerm-arch-remove.sh
    depends:
      - "pipewire"
      - "wireplumber"
      - "alsa-lib"
      - "webkit2gtk-4.1"
      - "gtk3"
      - "dbus"
      - "gcc-libs"
      - "glibc"
    suggests:
      - "rtkit"
      - "polkit"
rpm:
  buildhost: audivane
  group: Applications/Multimedia
  summary: System-wide bit-perfect DSP for PipeWire
archlinux:
  packager: "Triet (@Triet1402)"
  scripts:
    postupgrade: $scripts/arch-upgrade.sh
EOF

if [ "${ARCH_ONLY:-0}" = 1 ] || [ "${ARCH_DEV:-0}" = 1 ]; then
  "$nfpm" package --config "$config" --packager archlinux --target "$out/"
  exit 0
fi
rm -f "$out"/*.deb "$out"/*.rpm "$out"/*.pkg.tar.zst "$out/SHA256SUMS"
for packager in deb rpm archlinux; do
  "$nfpm" package --config "$config" --packager "$packager" --target "$out/" | sed 's/^/  /'
done
(cd "$out" && sha256sum -- *.deb *.rpm *.pkg.tar.zst > SHA256SUMS)
echo "packages in $out:"
(cd "$out" && ls -l --block-size=K -- *.deb *.rpm *.pkg.tar.zst | awk '{print "  " $5 "  " $9}')
