#!/usr/bin/env bash
# shellcheck shell=bash
#
# Add the bundled stem model to a staged package tree from build.sh, between
# build.sh and package.sh / appimage.sh (release.sh runs it). The engine
# finds it in /usr/share/audivane-dsp/stems.
#
# Usage: stems.sh <stage-dir>
#   AUDIVANE_STEMS_BUNDLE  the model archive (.zip) or its unpacked folder;
#                          unset: the packages ship without it (users can
#                          still import a model)
set -euo pipefail

stage=$(cd "${1:?usage: stems.sh <stage-dir>}" && pwd)
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
r=$stage/root
[ -d "$r/usr/bin" ] || { echo "error: $r has no staged binaries" >&2; exit 1; }
dest=$r/usr/share/audivane-dsp/stems
lic=$r/usr/share/licenses/audivane-dsp

rm -rf -- "$dest" "$lic/StemgenRT-LICENSE.txt"
rmdir "$r/usr/share/audivane-dsp" 2>/dev/null || true
if [ -z "${AUDIVANE_STEMS_BUNDLE:-}" ]; then
  echo "note: AUDIVANE_STEMS_BUNDLE is not set: packaging without the bundled stem model"
  exit 0
fi
"$here/../stems-bundle.sh" "$AUDIVANE_STEMS_BUNDLE" "$dest" "$lic/THIRD_PARTY_LICENSES.txt"
if [ -f "$dest/LICENSE-StemgenRT.txt" ]; then
  install -m644 "$dest/LICENSE-StemgenRT.txt" "$lic/StemgenRT-LICENSE.txt"
fi
