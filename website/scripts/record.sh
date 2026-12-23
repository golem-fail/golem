#!/usr/bin/env bash
# Record the showcase flow on a CI device and turn the run into the site's
# media. Needs golem and ffmpeg. Three tries: a cold device can miss a tap or
# start golem's companion too late, and a download for the build can fail.
#
#   website/scripts/record.sh ios <udid>   reboots that simulator; CI picks one
#   website/scripts/record.sh android      uses the running emulator

set -euo pipefail

PLATFORM="${1:?usage: record.sh <ios|android>}"
cd "$(dirname "$0")/../.."
OUT=site-run
GOLEM_ARGS=()

# macOS has no `timeout`.
limit() { perl -e 'alarm shift; exec @ARGV' "$@"; }

boot_ios() {
  xcrun simctl shutdown "$UDID" 2>/dev/null || true
  xcrun simctl boot "$UDID" || return 1
  limit 600 xcrun simctl bootstatus "$UDID" >/dev/null || return 1
  bash scripts/install-test-app.sh ios "$UDID" fail.golem.test install-only ||
    bash scripts/install-test-app.sh ios "$UDID" fail.golem.test || return 1
  echo "host memory with the simulator booted:"
  /usr/bin/vm_stat | head -5
}

# golem 0.24.0 claims no device while the host has under 2 GB free, and retries
# without end or message. A hosted macOS runner has 7 GB, and its one simulator
# is already up, so the limit protects nothing here: golem reads `vm_stat`, and
# this one, for golem alone, reports 4 GB. Remove it when golem no longer holds
# back a booted device.
report_free_memory() {
  SHIM="$(mktemp -d)"
  cat > "$SHIM/vm_stat" <<'EOF'
#!/bin/sh
echo "Mach Virtual Memory Statistics: (page size of 16384 bytes)"
echo "Pages free: 262144."
EOF
  chmod +x "$SHIM/vm_stat"
  export PATH="$SHIM:$PATH"
}

case "$PLATFORM" in
  ios)
    UDID="${2:-}"
    if [[ -z "$UDID" && "${CI:-}" != true ]]; then
      echo "error: name the simulator, because it gets rebooted" >&2
      exit 1
    fi
    # The plain model ("iPhone 17") of the newest iOS.
    [[ -n "$UDID" ]] || UDID="$(xcrun simctl list devices available --json | jq -r '
      [.devices | to_entries[]
        | (.key | capture("iOS-(?<a>[0-9]+)-(?<b>[0-9]+)")? | [(.a | tonumber), (.b | tonumber)]) as $os
        | .value[]
        | select(.name | test("^iPhone [0-9]+$"))
        | {os: $os, model: (.name | ltrimstr("iPhone ") | tonumber), udid}]
      | sort_by(.os, .model) | last | .udid')"
    [[ "$UDID" != null ]] || { echo "error: no iPhone simulator" >&2; exit 1; }
    GOLEM_ARGS=(--device "$UDID" --no-build)
    # Build before the simulator boots: a hosted runner has no room for both,
    # and golem's companion then starts too late. The install at the end of
    # this can't work yet. The `install-only` in boot_ios does it, and
    # builds again when this build failed.
    xcrun simctl shutdown "$UDID" 2>/dev/null || true
    bash scripts/install-test-app.sh ios "$UDID" fail.golem.test || true
    # Only on a throwaway runner: elsewhere the limit is there for a reason.
    if [[ "${CI:-}" == true ]]; then report_free_memory; fi
    ;;
  android)
    # The app builds beside the idle emulator, which starves it: without this,
    # "Pixel Launcher isn't responding" covers the app.
    adb shell settings put global hide_error_dialogs 1
    ;;
  *) echo "error: unknown platform $PLATFORM" >&2; exit 1 ;;
esac

for try in 1 2 3; do
  echo "── $PLATFORM, try $try"
  rm -rf "$OUT"
  if { [[ "$PLATFORM" != ios ]] || boot_ios; } &&
     limit 1200 golem run e2e/site/showcase.test.toml --platform "$PLATFORM" \
       ${GOLEM_ARGS[@]+"${GOLEM_ARGS[@]}"} --output human --output-dir "$OUT" &&
     node website/scripts/collect-media.mjs "$OUT" "$PLATFORM"; then
    exit 0
  fi
  echo "── try $try failed; golem's log and the device commands still running:"
  tail -n 40 ~/.golem/golem.log 2>/dev/null || true
  pgrep -fl 'simctl|xcodebuild|gradle|adb ' | cut -c1-200 || true
  sleep 30
done
exit 1
