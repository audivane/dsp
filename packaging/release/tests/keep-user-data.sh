#!/usr/bin/env bash
# Exercise the removal hooks with a fake user and no access to host services.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
home=$(mktemp -d)
trap 'rm -rf -- "$home"' EXIT
getent() { echo "example:x:1001:1001::$home:/bin/sh"; }
timeout() { shift; "$@"; }
systemctl() { :; }
pkill() { :; }
runuser() { :; }
paths=(.config/audivane-dsp .config/audivane-dsp.backup-1 .config/com.audivane.dsp
       .local/state/audivane-dsp .local/share/com.audivane.dsp)
for path in "${paths[@]}"; do
  mkdir -p "$home/$path"
  echo saved >"$home/$path/test"
done
source "$here/postinstall.sh"
source "$here/../arch/audivane-dsp.install"
for hook in 'audivane_prerm deb remove' 'audivane_prerm rpm 0' 'audivane_prerm arch-remove' pre_remove; do
  $hook
  for path in "${paths[@]}"; do
    grep -qx saved "$home/$path/test"
  done
done
