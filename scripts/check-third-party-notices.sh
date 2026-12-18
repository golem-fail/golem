#!/usr/bin/env bash
set -euo pipefail

# CI gate for the third-party notices that package-release.sh ships:
#   1. every Rust crate in the golem binary is under a licence about.toml
#      accepts, and cargo-about can find its licence text;
#   2. every library the Android companion declares has an entry in
#      companions/android/THIRD-PARTY-NOTICES.md, which is hand-maintained;
#   3. every file vendored into the run viewer is in its manifest, under a
#      licence about.toml accepts, with the licence's text beside it.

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

vendor=golem-orchestrator/src/viewer/web/vendor
python3 - "$vendor" about.toml <<'PY'
import json, os, re, sys
vendor, about = sys.argv[1], sys.argv[2]
accepted = re.findall(r'"([^"]+)"', re.search(r'accepted\s*=\s*\[(.*?)\]', open(about).read(), re.S).group(1))
manifest = json.load(open(os.path.join(vendor, "manifest.json")))
errors, listed = [], {"manifest.json"}
for lib in manifest["libraries"]:
    name = lib.get("name", "?")
    for key in ("name", "version", "license", "source", "license_file", "files"):
        if not lib.get(key):
            errors.append(f"{name}: no {key}")
    if lib.get("license") and lib["license"] not in accepted:
        errors.append(f"{name}: licence {lib['license']} is not accepted in {about}")
    for f in lib.get("files", []) + [lib.get("license_file") or ""]:
        if f and not os.path.isfile(os.path.join(vendor, f)):
            errors.append(f"{name}: {f} is missing from {vendor}")
        listed.add(f)
for root, _, files in os.walk(vendor):
    for f in files:
        rel = os.path.relpath(os.path.join(root, f), vendor)
        if rel not in listed:
            errors.append(f"{vendor}/{rel} is vendored but not in manifest.json")
for e in errors:
    print(f"error: {e}", file=sys.stderr)
sys.exit(1 if errors else 0)
PY
echo "✓ run viewer's vendored files listed in $vendor/manifest.json"
