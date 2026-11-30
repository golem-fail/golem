#!/usr/bin/env bash
set -euo pipefail

# CI gate for the third-party notices that package-release.sh ships:
#   1. every Rust crate in the golem binary is under a licence about.toml
#      accepts, and cargo-about can find its licence text;
#   2. every library the Android companion declares has an entry in
#      companions/android/THIRD-PARTY-NOTICES.md, which is hand-maintained.

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

"$ROOT/scripts/package-release.sh" --check
# Offline: the gate only judges licence expressions, and a crate repo that is
# slow or down shouldn't fail CI. Releases run online for fuller texts.
cargo fetch --locked --quiet
cargo about generate --frozen --fail \
    -c about.toml -m golem-cli/Cargo.toml -o /dev/null about.hbs
echo "✓ Rust crate licences accepted"

notices=companions/android/THIRD-PARTY-NOTICES.md
missing=0
while read -r artifact; do
    if ! grep -qF "$artifact" "$notices"; then
        echo "error: $artifact is a companion dependency but has no entry in $notices" >&2
        missing=1
    fi
done < <(sed -nE "s/^[[:space:]]*[A-Za-z]*[Ii]mplementation[[:space:]]+['\"]([^:'\"]+):([^:'\"]+):.*/\1:\2/p" \
    companions/android/app/build.gradle)
[ "$missing" -eq 0 ] || exit 1
echo "✓ Android companion dependencies listed in $notices"
