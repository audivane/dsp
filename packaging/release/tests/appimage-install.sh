#!/usr/bin/env bash
# Check a complete Linux release in a disposable home without a session bus.
set -euo pipefail
app=$(realpath "${1:?expected a bundled DSP AppImage}")
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
cd "$tmp"
"$app" --appimage-extract >/dev/null
export HOME="$tmp/test home" APPDIR="$tmp/squashfs-root"
unset XDG_CONFIG_HOME XDG_DATA_HOME XDG_RUNTIME_DIR
mkdir -p "$HOME/bin"
export AUDIVANE_SYSTEM_ENGINE="$tmp/unused" PATH="$HOME/bin:/usr/bin:/bin"
printf '#!/bin/sh\nexit 1\n' > "$HOME/bin/systemctl"
chmod +x "$HOME/bin/systemctl"
lib="$HOME/.local/lib/audivane-dsp"
run() { "$APPDIR/AppRun" "$@"; }
run --install --no-login-start
for tool in ffmpeg ffprobe ldac_helper; do
  test -x "$lib/codecs/$tool"
  cmp "$APPDIR/usr/lib/audivane-dsp/codecs/$tool" "$lib/codecs/$tool"
done
test -s "$lib/codecs/libaudivane-codecs.so"
test -s "$lib/licenses/codecs/ldac/enc/NOTICE"
for slot in small medium quality; do
  (cd "$lib/stems/$slot" && sha256sum -c SHA256SUMS)
done
# Upgrade from an older manifest and verify ownership of obsolete files.
echo old > "$lib/VERSION"
touch "$lib/stems/old.bin" "$lib/keep"
printf 'f %s\n' "$lib/stems/old.bin" >> "$lib/MANIFEST"
run --install --no-login-start
test ! -e "$lib/stems/old.bin"
test -x "$lib/codecs/ffmpeg"
run --uninstall
test -f "$lib/keep"
test ! -e "$lib/codecs"
test ! -e "$lib/stems"
test ! -e "$lib/licenses"
echo 'AppImage install, upgrade and removal passed'
