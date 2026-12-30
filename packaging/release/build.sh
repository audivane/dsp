#!/usr/bin/env bash
# shellcheck shell=bash
#
# Build the release binaries and stage the package tree.
#
# Must run on the Ubuntu 24.04 baseline (glibc 2.39) so the binaries also run
# on Debian/Ubuntu 24.04+, Fedora 40+ and Arch: natively on a GitHub
# ubuntu-24.04 runner, or locally inside the rootless root that
# packaging/release/baseline.sh provides. packaging/release/package.sh then
# turns the staged tree into .deb, .rpm and .pkg.tar.zst.
#
# Usage: build.sh <source-dir> <stage-dir>
#   CARGO_TARGET_DIR   where cargo builds (default <source-dir>/target);
#                      keep it between runs for fast rebuilds
#   SKIP_TESTS=1       skip the protocol unit tests
#   ARCH_ONLY=1        local optimized Arch build (thin LTO, cgu=16 on engine)
#   ARCH_DEV=1         fast local Arch build (thin LTO engine, unoptimized UI/web)
#   AUDIVANE_STEMS_BUNDLE  the stem model archive or folder to bundle
#                      (packaging/release/stems.sh; release.sh runs that
#                      after this script instead, outside the baseline root)
#
# Output in <stage-dir>:
#   root/              the file tree every package installs
#   deb-depends.txt    shared-library dependencies (dpkg-shlibdeps)
#   timings.txt        seconds per stage
set -euo pipefail

src=$(cd "${1:?usage: build.sh <source-dir> <stage-dir>}" && pwd)
stage=${2:?usage: build.sh <source-dir> <stage-dir>}
target=${CARGO_TARGET_DIR:-$src/target}
mkdir -p "$stage"
stage=$(cd "$stage" && pwd)
export CARGO_TERM_COLOR=never

log() { printf '\n==> %s\n' "$*"; }
timings=()
stage_start() { _t0=$(date +%s); log "$1"; _name=$1; }
stage_end() { timings+=("$(( $(date +%s) - _t0 ))s  $_name"); }

grep -q '^VERSION_ID="24.04"' /etc/os-release 2>/dev/null \
  || echo "warning: not Ubuntu 24.04; the binaries may need a newer glibc than the 24.04 baseline" >&2

cd "$src"

# Keep the frontend, engine, gateway and CLI in sync even if the model
# files are staged later by the host.
export VITE_STEMS=0
engine_feature=
gateway_feature=
if [ "${AUDIVANE_WITH_STEMS:-0}" = 1 ] || [ -n "${AUDIVANE_STEMS_BUNDLE:-}" ]; then
  export VITE_STEMS=1
  engine_feature=--features=audivane-dsp-daemon/stems
  gateway_feature=--features=audivane-web/stems,audivane-dsp-cli/stems
fi

if [ "${ARCH_DEV:-0}" = 1 ]; then
  target=$target/arch-dev
  export SKIP_TESTS=1
  unset CARGO_BUILD_JOBS
  # Keep the audio engine on thin LTO (lto=off regresses complex circuits by 34-72%)
  # while leaving the UI and gateway unoptimized for fast iteration.
  export CARGO_PROFILE_RELEASE_OPT_LEVEL=3 CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
  export CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_INCREMENTAL=false
  export CARGO_PROFILE_RELEASE_UI_OPT_LEVEL=0 CARGO_PROFILE_RELEASE_UI_CODEGEN_UNITS=256
  export CARGO_PROFILE_RELEASE_UI_LTO=off CARGO_PROFILE_RELEASE_UI_INCREMENTAL=true
  stage_start "frontend"
  (
    cd app
    if [ ! -x node_modules/.bin/vite ] || ! cmp -s package-lock.json node_modules/.arch-lock ||
       ! cmp -s package.json node_modules/.arch-package; then
      npm ci --no-audit --no-fund --loglevel=error
      cp package-lock.json node_modules/.arch-lock
      cp package.json node_modules/.arch-package
    fi
    # Tauri embeds dist. Preserve its timestamps when Vite produced identical files.
    node_modules/.bin/vite build --minify false --outDir ../arch-ui
    if ! diff -qr dist ../arch-ui >/dev/null 2>&1; then
      rm -rf dist
      mv ../arch-ui dist
    else
      rm -rf ../arch-ui
    fi
  )
elif [ "${ARCH_ONLY:-0}" = 1 ]; then
  export SKIP_TESTS=1
  # Sweet spot: thin LTO + 16 CGUs is ~2.3x faster to build and within 0-5% of fat LTO runtime.
  export CARGO_PROFILE_RELEASE_OPT_LEVEL=3 CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
  export CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_INCREMENTAL=false
  stage_start "frontend (vite build)"
  (
    cd app
    if [ ! -x node_modules/.bin/vite ] || ! cmp -s package-lock.json node_modules/.arch-lock ||
       ! cmp -s package.json node_modules/.arch-package; then
      npm ci --no-audit --no-fund --loglevel=error
      cp package-lock.json node_modules/.arch-lock
      cp package.json node_modules/.arch-package
    fi
    npm run build
  )
else
stage_start "frontend (npm ci + vite build)"
(cd app && npm ci --no-audit --no-fund --loglevel=error && npm run build)
fi
stage_end

# The engine (fat LTO on --release, thin LTO on local Arch builds) and the
# desktop app (thin LTO, [profile.release-ui]) build concurrently in separate
# target dirs. CLI and firewall helper also use release-ui so fat LTO stays
# strictly on the audio daemon.
stage_start "Rust binaries"
engine_dir=$target/engine
web_dir=$target/app
if [ "${ARCH_DEV:-0}" = 1 ]; then
  # Cargo inherits GNU Make's jobserver. Separate target directories
  # let the gateway/CLI compile concurrently without unifying Tauri features.
  web_dir=$target/web
  export engine_dir target stage web_dir engine_feature gateway_feature
  make -j"${ARCH_JOBS:-$(nproc)}" -f - <<'MAKE' || { tail -40 "$stage"/*.log; exit 1; }
.PHONY: all engine desktop gateway
all: engine desktop gateway
engine:
	+cargo build --release --locked --target-dir "$$engine_dir" -p audivane-dsp-daemon $$engine_feature > "$$stage/engine.log" 2>&1
desktop:
	+cargo build --profile release-ui --locked --target-dir "$$target/app" -p audivane-dsp-ui --features custom-protocol > "$$stage/app.log" 2>&1
gateway:
	+cargo build --profile release-ui --locked --target-dir "$$web_dir" -p audivane-web -p audivane-dsp-cli -p audivane-web-firewall $$gateway_feature > "$$stage/web.log" 2>&1
MAKE
  status=0
else
cargo build --release --locked --target-dir "$engine_dir" \
  -p audivane-dsp-daemon ${engine_feature:+"$engine_feature"} > "$stage/engine.log" 2>&1 &
engine=$!
# The web gateway, CLI and firewall helper follow the app in the same target
# dir (shared crates, release-ui profile). Their own invocation avoids unifying
# features and linking them with the app library's Tauri half.
{
  cargo build --profile release-ui --locked --target-dir "$target/app" \
    -p audivane-dsp-ui --features custom-protocol > "$stage/app.log" 2>&1 \
    && cargo build --profile release-ui --locked --target-dir "$target/app" \
      -p audivane-web -p audivane-dsp-cli -p audivane-web-firewall ${gateway_feature:+"$gateway_feature"} > "$stage/web.log" 2>&1
} &
app=$!
tests=
if [ "${SKIP_TESTS:-0}" != 1 ]; then
  CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
    cargo test --release --locked --target-dir "$target/tests" -p audivane-protocol -q \
    > "$stage/tests.log" 2>&1 &
  tests=$!
fi
status=0
wait "$engine" || { status=1; echo "engine build failed:"; tail -40 "$stage/engine.log"; }
wait "$app" || {
  status=1
  echo "app or web gateway build failed:"
  tail -40 "$stage/app.log"
  [ ! -f "$stage/web.log" ] || tail -40 "$stage/web.log"
}
if [ -n "$tests" ]; then
  wait "$tests" || { status=1; echo "protocol tests failed:"; tail -60 "$stage/tests.log"; }
  grep -h '^test result' "$stage/tests.log" | tail -3 || true
fi
fi
grep -h 'Finished' "$stage/engine.log" "$stage/app.log" "$stage/web.log" 2>/dev/null || true
[ "$status" = 0 ] || exit 1
stage_end

stage_start "stage package tree"
rm -rf "$stage/root"
r=$stage/root
install -Dm755 "$engine_dir/release/audivane-dsp" "$r/usr/bin/audivane-dsp"
install -Dm755 "$web_dir/release-ui/avdsp" "$r/usr/bin/avdsp"
install -Dm755 "$target/app/release-ui/audivane-dsp-ui" "$r/usr/bin/audivane-dsp-ui"
install -Dm755 "$web_dir/release-ui/audivane-web" "$r/usr/bin/audivane-web"
# The web gateway's firewall helper, the packages' one program run as root
# (pkexec or sudo), and its polkit action. Not in the AppImage.
install -Dm755 "$web_dir/release-ui/audivane-web-firewall" \
  "$r/usr/lib/audivane-dsp/audivane-web-firewall"
install -Dm644 packaging/org.audivane.dsp.web-firewall.policy \
  "$r/usr/share/polkit-1/actions/org.audivane.dsp.web-firewall.policy"
strip --strip-unneeded "$r/usr/bin/audivane-dsp" "$r/usr/bin/avdsp" "$r/usr/bin/audivane-dsp-ui" \
  "$r/usr/bin/audivane-web" "$r/usr/lib/audivane-dsp/audivane-web-firewall"

install -Dm644 packaging/audivane-dsp.service "$r/usr/lib/systemd/user/audivane-dsp.service"
sed -i 's#^ExecStart=.*#ExecStart=/usr/bin/audivane-dsp --foreground#' \
  "$r/usr/lib/systemd/user/audivane-dsp.service"
install -Dm644 packaging/audivane-web.service "$r/usr/lib/systemd/user/audivane-web.service"
sed -i 's#^ExecStart=.*#ExecStart=/usr/bin/audivane-web#' \
  "$r/usr/lib/systemd/user/audivane-web.service"
# The built UI the gateway serves (the same app/dist the desktop app embeds).
(cd app/dist && find . -type f | sort | while read -r f; do
  install -Dm644 "$f" "$r/usr/share/audivane-dsp/web/${f#./}"
done)
[ -f "$r/usr/share/audivane-dsp/web/index.html" ] || { echo "error: app/dist has no index.html" >&2; exit 1; }
# File name = the window's Wayland app ID (the binary name); see PKGBUILD.
install -Dm644 packaging/arch/audivane-dsp-ui.desktop "$r/usr/share/applications/audivane-dsp-ui.desktop"
install -Dm644 assets/brand/audivane-dsp-icon.svg "$r/usr/share/icons/hicolor/scalable/apps/audivane-dsp.svg"
for size in 16 24 32 48 64 128 256 512; do
  install -Dm644 "assets/brand/icons/audivane-$size.png" \
    "$r/usr/share/icons/hicolor/${size}x${size}/apps/audivane-dsp.png"
done
install -Dm644 LICENSE "$r/usr/share/licenses/audivane-dsp/LICENSE"
# Third-party notices: crates and npm packages in the binaries, the bundled
# fonts (Geist and renamed IBM Plex Mono subsets, SIL OFL 1.1) and the
# target-curve data.
lic=$r/usr/share/licenses/audivane-dsp
install -Dm644 packaging/THIRD_PARTY_LICENSES.txt "$lic/THIRD_PARTY_LICENSES.txt"
for notice in COPYING LC3-COPYING aptx/COPYING.LGPLv2.1 sbc/COPYING.LGPLv2.1 ldac/enc/LICENSE ldac/enc/NOTICE ldac/dec/LICENSE; do
  install -Dm644 "crates/live-codec/vendor/$notice" "$lic/codecs/$notice"
done
install -Dm644 app/src/assets/fonts/OFL-IBM-Plex.txt "$lic/OFL-IBM-Plex.txt"
install -Dm644 app/src/assets/fonts/OFL-Geist.txt "$lic/OFL-Geist.txt"
install -Dm644 docs/font-licensing.md "$lic/font-licensing.md"
install -Dm644 app/src/assets/targets/SOURCES.md "$lic/targets-SOURCES.md"
install -Dm644 app/src/assets/research-targets/SOURCES.md "$lic/research-targets-SOURCES.md"
install -Dm644 DEV.md "$r/usr/share/doc/audivane-dsp/DEV.md"
install -Dm644 docs/control-plane.md "$r/usr/share/doc/audivane-dsp/control-plane.md"
install -Dm644 docs/web-gateway.md "$r/usr/share/doc/audivane-dsp/web-gateway.md"
if [ -n "${AUDIVANE_STEMS_BUNDLE:-}" ]; then
  packaging/release/stems.sh "$stage"
else
  echo "note: no AUDIVANE_STEMS_BUNDLE here: staged without the bundled stem model (packaging/release/stems.sh adds it)"
fi

# Debian dependencies from the libraries the binaries actually link
# (dpkg-shlibdeps needs a debian/control in the working directory).
if [ "${ARCH_DEV:-0}" != 1 ] && command -v dpkg-shlibdeps >/dev/null; then
  tmp=$(mktemp -d)
  mkdir -p "$tmp/debian"
  printf 'Source: audivane-dsp\n\nPackage: audivane-dsp\nArchitecture: amd64\n' > "$tmp/debian/control"
  (cd "$tmp" && dpkg-shlibdeps -O "$r/usr/bin/audivane-dsp" "$r/usr/bin/avdsp" "$r/usr/bin/audivane-dsp-ui" \
    "$r/usr/bin/audivane-web" "$r/usr/lib/audivane-dsp/audivane-web-firewall" 2>/dev/null) \
    | sed -n 's/^shlibs:Depends=//p' > "$stage/deb-depends.txt"
  rm -rf "$tmp"
  echo "deb shared-library depends: $(cat "$stage/deb-depends.txt")"
fi
stage_end

printf '%s\n' "${timings[@]}" > "$stage/timings.txt"
log "build timings"
cat "$stage/timings.txt"
