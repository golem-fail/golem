#!/usr/bin/env bash
# Record the showcase flow on a CI device and turn the run into the site's
# media. Needs golem and ffmpeg. Two tries: a cold device can miss a tap, and a
# download for the app's build can fail.
#
#   website/scripts/record.sh ios        picks and boots a simulator
#   website/scripts/record.sh android    uses the running emulator

set -euo pipefail

PLATFORM="${1:?usage: record.sh <ios|android>}"
cd "$(dirname "$0")/../.."
OUT=site-run
DEVICE_ARGS=()

# macOS has no `timeout`.
limit() { perl -e 'alarm shift; exec @ARGV' "$@"; }

# After `bootstatus`, a slow host's simulator can still leave `simctl` calls
# hanging, and golem waits for its own without a limit. Wait until they answer.
boot_ios() {
  xcrun simctl shutdown "$UDID" 2>/dev/null || true
  xcrun simctl boot "$UDID"
  limit 600 xcrun simctl bootstatus "$UDID" >/dev/null
  for _ in $(seq 20); do
    if limit 20 xcrun simctl listapps "$UDID" >/dev/null 2>&1 &&
       limit 20 xcrun simctl spawn "$UDID" defaults read com.apple.springboard >/dev/null 2>&1; then
      echo "simulator $UDID answers"
      return
    fi
    sleep 5
  done
  echo "error: simulator $UDID does not answer" >&2
  return 1
}

case "$PLATFORM" in
  ios)
    # The plain model ("iPhone 17") of the newest iOS.
    UDID="$(xcrun simctl list devices available --json | jq -r '
      [.devices | to_entries[]
        | (.key | capture("iOS-(?<a>[0-9]+)-(?<b>[0-9]+)")? | [(.a | tonumber), (.b | tonumber)]) as $os
        | .value[]
        | select(.name | test("^iPhone [0-9]+$"))
        | {os: $os, model: (.name | ltrimstr("iPhone ") | tonumber), udid}]
      | sort_by(.os, .model) | last | .udid')"
    [[ "$UDID" != null ]] || { echo "error: no iPhone simulator" >&2; exit 1; }
    DEVICE_ARGS=(--device "$UDID")
    ;;
  android)
    # The app builds beside the idle emulator, which starves it: without this,
    # "Pixel Launcher isn't responding" covers the app.
    adb shell settings put global hide_error_dialogs 1
    ;;
  *) echo "error: unknown platform $PLATFORM" >&2; exit 1 ;;
esac

for try in 1 2; do
  echo "── $PLATFORM, try $try"
  rm -rf "$OUT"
  if { [[ "$PLATFORM" != ios ]] || boot_ios; } &&
     limit 1320 golem run e2e/site/showcase.test.toml --platform "$PLATFORM" \
       ${DEVICE_ARGS[@]+"${DEVICE_ARGS[@]}"} --output human --output-dir "$OUT" &&
     node website/scripts/collect-media.mjs "$OUT" "$PLATFORM"; then
    exit 0
  fi
  echo "── try $try failed; golem's log and the device commands still running:"
  tail -n 40 ~/.golem/golem.log 2>/dev/null || true
  pgrep -fl 'simctl|xcodebuild|gradle|adb ' | cut -c1-200 || true
  sleep 30
done
exit 1
