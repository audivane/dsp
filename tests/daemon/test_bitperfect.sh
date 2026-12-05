#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd -- "$script_dir/../.." && pwd)"
bin_dir="${1:-$root/target/fastrel}"
substream="${2:-1}"
# The word the engine negotiates with the card (`formats` pins it): the
# loopback takes each, so every packer is checked end to end.
format="${3:-s32}"

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

if (( $# > 3 )) || [[ ! "$substream" =~ ^[0-9]+$ ]]; then
  fail "Usage: $0 [binary-dir [loopback-substream [s32|s24_3|s16]]]"
fi
case "$format" in
  s32) alsa_format=S32_LE bits=24 ;;
  s24_3) alsa_format=S24_3LE bits=24 ;;
  s16) alsa_format=S16_LE bits=16 ;;
  *) fail "Unknown format: $format (s32, s24_3 or s16)" ;;
esac
for command in arecord dbus-daemon flock pipewire pw-play python3 timeout wireplumber; do
  command -v "$command" >/dev/null || fail "Missing command: $command"
done
for binary in audivane-dsp avdsp; do
  [[ -x "$bin_dir/$binary" ]] || fail "Build $binary and pass its binary directory"
done

lock="${AUDIVANE_RIG_LOCK:-/tmp/audivane-rig.lock}"
[[ -f "$lock" ]] || touch -- "$lock"
exec 9<"$lock"
flock -n 9 || fail "Live audio rig is locked: $lock"
for pcm in pcm0p pcm1c; do
  status="/proc/asound/Loopback/$pcm/sub$substream/status"
  [[ -r "$status" ]] || fail "Loopback endpoint is unavailable: $status"
  [[ $(<"$status") == closed ]] || fail "Loopback endpoint is in use: $status"
done

mkdir -p -- "$root/target"
run_dir="$(mktemp -d "$root/target/bitperfect.XXXXXX")"
bus_pid= pw_pid= policy_pid= daemon_pid= record_pid= play_pid=

cleanup() {
  local rc=$? pid log
  for pid in "$play_pid" "$record_pid" "$daemon_pid" "$policy_pid" "$pw_pid" "$bus_pid"; do
    [[ -n "$pid" ]] || continue
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  if (( rc != 0 )); then
    for log in "$run_dir/"*.log; do
      [[ -f "$log" ]] || continue
      echo "--- ${log##*/} ---" >&2
      tail -n 40 -- "$log" >&2
    done
  fi
  rm -rf -- "$run_dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

wait_for_socket() {
  local path=$1 pid=$2 tries=${3:-100} attempt
  for ((attempt = 0; attempt < tries; attempt++)); do
    [[ -S "$path" ]] && return
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.05
  done
  fail "Socket did not appear: $path"
}

export TMPDIR="$run_dir"
export XDG_RUNTIME_DIR="$run_dir" XDG_CONFIG_HOME="$run_dir/config"
export XDG_STATE_HOME="$run_dir/state" XDG_CACHE_HOME="$run_dir/cache"
export XDG_DATA_HOME="$run_dir/data"
export PIPEWIRE_RUNTIME_DIR="$run_dir"
export PIPEWIRE_CORE=audivane-bitperfect PIPEWIRE_REMOTE=audivane-bitperfect
export DBUS_SESSION_BUS_ADDRESS="unix:path=$run_dir/bus"
export AUDIVANE_DSP_SOCKET="$run_dir/ctl"

# The daemon reserves the card on this bus. Session services cannot be activated.
cat > "$run_dir/dbus.conf" <<'EOF'
<busconfig>
  <type>session</type>
  <listen>unix:abstract=audivane-bitperfect</listen>
  <policy context="default">
    <allow own="*"/>
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
  </policy>
</busconfig>
EOF
dbus-daemon --config-file="$run_dir/dbus.conf" --address="$DBUS_SESSION_BUS_ADDRESS" \
  --nofork > "$run_dir/dbus.log" 2>&1 &
bus_pid=$!
wait_for_socket "$run_dir/bus" "$bus_pid"

cat > "$run_dir/pipewire.conf" <<'EOF'
context.properties = {
    core.daemon = true
    default.clock.rate = 48000
    default.clock.quantum = 1024
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-client-device }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-session-manager }
]
EOF
pipewire -c "$run_dir/pipewire.conf" > "$run_dir/pipewire.log" 2>&1 &
pw_pid=$!
wait_for_socket "$run_dir/$PIPEWIRE_CORE" "$pw_pid"

# The policy profile links streams without starting any hardware monitors.
wireplumber --profile policy > "$run_dir/wireplumber.log" 2>&1 &
policy_pid=$!

cat > "$run_dir/engine.json" <<EOF
{
  "device": "hw:Loopback,0,$substream",
  "formats": ["$format"],
  "dsp_enabled": false,
  "quantum": 1024,
  "rate": {"follow_source": false, "allowed_rates": [48000], "default_rate": 48000},
  "routing": {"mode": "apps", "rules": []},
  "volume": {"mode": "software", "volume_db": 0}
}
EOF
"$bin_dir/audivane-dsp" --config "$run_dir/engine.json" --socket "$AUDIVANE_DSP_SOCKET" \
  --foreground > "$run_dir/daemon.log" 2>&1 &
daemon_pid=$!
wait_for_socket "$AUDIVANE_DSP_SOCKET" "$daemon_pid" 600
"$bin_dir/avdsp" ctl --json status > "$run_dir/status.log"
python3 - "$run_dir/status.log" "$format" <<'PY'
import json
import sys

with open(sys.argv[1]) as file:
    status = json.load(file)
expected = {"state": "ready", "graph_rate": 48000, "output_rate": 48000,
            "format": sys.argv[2], "ratio": 1, "dsp_enabled": False}
if any(status.get(key) != value for key, value in expected.items()):
    sys.exit(f"Unexpected engine status, expected {expected}")
PY

python3 "$script_dir/analyze_rig.py" gen_bitperfect "$run_dir/source.wav" 48000 3 "$bits"
echo "Capturing the daemon's 48 kHz $alsa_format output on Loopback substream $substream"
timeout -k 2 12 arecord -D "hw:Loopback,1,$substream" -f "$alsa_format" -r 48000 -c 2 -t wav \
  -d 6 "$run_dir/capture.wav" > "$run_dir/arecord.log" 2>&1 &
record_pid=$!
sleep 0.5
timeout -k 2 12 pw-play --target audivane_dsp --volume=1.0 "$run_dir/source.wav" \
  > "$run_dir/pw-play.log" 2>&1 &
play_pid=$!
wait "$play_pid" || fail "PipeWire playback failed"
play_pid=
wait "$record_pid" || fail "ALSA capture failed"
record_pid=

python3 "$script_dir/analyze_rig.py" verify_bitperfect_full "$run_dir/source.wav" "$run_dir/capture.wav"
