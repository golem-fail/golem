#!/usr/bin/env bash
set -euo pipefail

# Package a built `golem` binary into a release tarball + .sha256. Shared by
# release.sh (macOS) and build-linux.sh (Linux musl) so every channel gets the
# same archive layout:
#
#   golem                      the binary, at the root (install.js and the
#                              Homebrew formula both expect it there)
#   LICENSE, LICENSES/         golem's licence notice and texts
#   companions/LICENSE         the companions' Apache-2.0 text
#   docs/licenses/MIT-0.txt    the templates' and examples' MIT-0 text
#   THIRD-PARTY-NOTICES.md     licences of the Rust crates and Android
#                              libraries compiled into the binary
#
# Usage:
#   scripts/package-release.sh --check
#       exit non-zero if a packaging tool is missing (run before the build)
#   scripts/package-release.sh <golem-binary> <dist-dir> <tarball-name>

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

require_tools() {
    command -v cargo-about >/dev/null 2>&1 || {
        echo "error: cargo-about not found; install it with" >&2
        echo "  cargo install --locked cargo-about@0.9.3" >&2
        exit 1
    }
}

if [ "${1:-}" = "--check" ]; then
    require_tools
    exit 0
fi

BIN="${1:?usage: package-release.sh <golem-binary> <dist-dir> <tarball-name>}"
DIST="${2:?missing <dist-dir>}"
TARBALL="${3:?missing <tarball-name>}"
[ -x "$BIN" ] || { echo "error: binary not found at $BIN" >&2; exit 1; }
require_tools

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

cp "$BIN" "$stage/golem"
cp "$ROOT/LICENSE" "$stage/"
cp -R "$ROOT/LICENSES" "$stage/"
mkdir -p "$stage/companions" "$stage/docs/licenses"
cp "$ROOT/companions/LICENSE" "$stage/companions/"
cp "$ROOT/docs/licenses/MIT-0.txt" "$stage/docs/licenses/"

echo "→ generating third-party notices…"
cargo about generate --locked --fail \
    -c "$ROOT/about.toml" -m "$ROOT/golem-cli/Cargo.toml" \
    -o "$stage/THIRD-PARTY-NOTICES.md" "$ROOT/about.hbs"
cat "$ROOT/companions/android/THIRD-PARTY-NOTICES.md" >> "$stage/THIRD-PARTY-NOTICES.md"

mkdir -p "$DIST"
tar czf "$DIST/$TARBALL" -C "$stage" \
    golem LICENSE LICENSES companions docs THIRD-PARTY-NOTICES.md
( cd "$DIST" \
  && { if command -v shasum >/dev/null 2>&1; then shasum -a 256 "$TARBALL"; else sha256sum "$TARBALL"; fi; } \
       > "$TARBALL.sha256" )

echo "✓ packaged $DIST/$TARBALL"
echo "  $(cat "$DIST/$TARBALL.sha256")"
