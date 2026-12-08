#!/usr/bin/env bash
# Start the shared e2e loopback server on an ephemeral port and print its base
# URL, which the flow captures with `save_to`.
#
# One server, two consumers: the browser flows navigate to fixture pages under
# `__pages__/`, and the HTTP flows call the `/__*` routes (see serve_page.py).
#
# A real origin, not a `data:` URL: cookies, web storage and WebMCP are all
# absent on an opaque origin, so a page served over http://127.0.0.1 is the only
# fixture that can exercise the whole browser surface.
set -euo pipefail

E2E_DIR="$(cd "$(dirname "$0")/.." && pwd)"
STATE_DIR="${TMPDIR:-/tmp}/golem-e2e-loopback"
mkdir -p "$STATE_DIR"
PORT_FILE="$STATE_DIR/port"
PID_FILE="$STATE_DIR/pid"

# A stale server from an interrupted run would serve the old page on the old
# port, so start from a clean slate every time.
[ -f "$PID_FILE" ] && kill "$(cat "$PID_FILE")" 2>/dev/null || true
rm -f "$PORT_FILE" "$PID_FILE"

python3 "$E2E_DIR/scripts/serve_page.py" "$E2E_DIR/__pages__/portal" "$PORT_FILE" \
    >/dev/null 2>&1 &
echo $! >"$PID_FILE"

for _ in $(seq 1 100); do
    [ -s "$PORT_FILE" ] && break
    sleep 0.1
done
[ -s "$PORT_FILE" ] || {
    echo "loopback server did not report a port within 10s" >&2
    exit 1
}

PORT="$(cat "$PORT_FILE")"
# A page opened in an Android device's browser reaches the host's loopback
# only through `adb reverse`. No adb, or no device, leaves nothing to do. Each
# call is cut off after a few seconds: a device that is still booting can
# block it, and the flow's own device doesn't need that one. (perl's alarm:
# macOS has no `timeout`; perl ends the call itself, so the shell reports no
# killed job.)
if command -v adb >/dev/null 2>&1; then
    for serial in $(adb devices 2>/dev/null | awk 'NR > 1 && $2 == "device" {print $1}'); do
        perl -e '$p = fork; exec @ARGV unless $p; $SIG{ALRM} = sub { kill 9, $p };
                 alarm 5; waitpid $p, 0' \
            adb -s "$serial" reverse "tcp:$PORT" "tcp:$PORT" >/dev/null 2>&1 || true
    done
fi

printf 'http://127.0.0.1:%s/' "$PORT"
