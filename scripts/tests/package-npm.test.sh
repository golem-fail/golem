#!/usr/bin/env bash
# Tests scripts/package-npm.mjs and the launcher it ships (npm/bin/cli.js),
# against fake release tarballs whose `golem` is a shell script. A bug in either
# reaches users as an npm install with no working `golem`, after the tag.
#
# Run directly or via `cargo t` (golem-cli/tests/package_npm.rs).

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
PASS=0
FAIL=0

ok() { PASS=$((PASS + 1)); echo "  ok - $1"; }
no() { FAIL=$((FAIL + 1)); echo "  NOT OK - $1"; [[ -n "${2:-}" ]] && echo "      $2"; }
check() { local label="$1"; shift; if "$@"; then ok "$label"; else no "$label"; fi; }
# rejects <label> <expected message> <command…>
rejects() {
  local label="$1" want="$2" out; shift 2
  if out="$("$@" 2>&1)"; then no "$label" "expected failure, got: $out"
  elif [[ "$out" == *"$want"* ]]; then ok "$label"
  else no "$label" "wrong message: $out"; fi
}
sha() { if command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1"; else sha256sum "$1"; fi; }

VERSION="$(sed -n 's/^  "version": "\(.*\)",$/\1/p' "$ROOT/npm/package.json")"
DIST="$WORK/dist"
mkdir -p "$DIST" "$WORK/stage/LICENSES"
printf '#!/bin/sh\necho "args:$*"\nexit 7\n' > "$WORK/stage/golem"
chmod 755 "$WORK/stage/golem"
echo licence > "$WORK/stage/LICENSE"
for triple in aarch64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
  t="golem-$VERSION-$triple.tar.gz"
  tar czf "$DIST/$t" -C "$WORK/stage" golem LICENSE LICENSES
  (cd "$DIST" && sha "$t" > "$t.sha256")
done

echo "package-npm.mjs"
if out="$(node "$ROOT/scripts/package-npm.mjs" "$DIST" "$WORK/out" 2>&1)"; then
  ok "packages a full set of tarballs"
else
  no "packages a full set of tarballs" "$out"
fi

out="$(node - "$WORK/out" "$VERSION" <<'JS' 2>&1
const assert = require('assert');
const fs = require('fs');
const [out, version] = process.argv.slice(2);
const read = (d) => JSON.parse(fs.readFileSync(`${out}/${d}/package.json`, 'utf8'));
const main = read('main');
assert.strictEqual(main.version, version);
assert.strictEqual(main.private, undefined, 'main SHALL be publishable');
assert.strictEqual(main.scripts, undefined, 'main SHALL have no install script');
const platforms = ['darwin-arm64', 'linux-x64', 'linux-arm64'];
assert.deepStrictEqual(
  main.optionalDependencies,
  Object.fromEntries(platforms.map((p) => [`${main.name}-${p}`, `npm:${main.name}@${version}-${p}`]))
);
for (const p of platforms) {
  const pkg = read(p);
  assert.strictEqual(pkg.name, main.name);
  assert.strictEqual(pkg.version, `${version}-${p}`);
  assert.deepStrictEqual([...pkg.os, ...pkg.cpu], p.split('-'));
  assert.strictEqual(pkg.preferUnplugged, true);
  assert.strictEqual(pkg.bin, undefined, 'a platform SHALL NOT claim the golem command');
  assert.ok(fs.statSync(`${out}/${p}/golem`).mode & 0o100, 'the binary SHALL be executable');
}
JS
)" && ok "manifests" || no "manifests" "$out"

check "source package refuses a direct publish" grep -q '"private": true' "$ROOT/npm/package.json"

cp -R "$DIST" "$WORK/tampered"
echo x >> "$WORK/tampered/golem-$VERSION-x86_64-unknown-linux-musl.tar.gz"
rejects "a tampered tarball" "checksum mismatch" node "$ROOT/scripts/package-npm.mjs" "$WORK/tampered" "$WORK/bad"
rm "$WORK/tampered/golem-$VERSION-aarch64-apple-darwin.tar.gz"
rejects "a missing tarball" "missing" node "$ROOT/scripts/package-npm.mjs" "$WORK/tampered" "$WORK/bad"

echo "launcher"
SCOPE="$WORK/app/node_modules/@golem-fail"
mkdir -p "$SCOPE"
cp -R "$WORK/out/main" "$SCOPE/golem"
# as <platform> <arch> <args…>: run the launcher as if on that host.
as() {
  local platform="$1" arch="$2"; shift 2
  printf "Object.defineProperty(process,'platform',{value:'%s'});Object.defineProperty(process,'arch',{value:'%s'});" \
    "$platform" "$arch" > "$WORK/host.js"
  node -r "$WORK/host.js" "$SCOPE/golem/bin/cli.js" "$@"
}
rejects "names the missing platform package" "@golem-fail/golem-linux-x64 is not installed" as linux x64
rejects "an unsupported platform" "unsupported platform win32-x64" as win32 x64
for p in darwin-arm64 linux-x64 linux-arm64; do cp -R "$WORK/out/$p" "$SCOPE/golem-$p"; done
for host in "darwin arm64" "linux x64" "linux arm64"; do
  # shellcheck disable=SC2086
  out="$(as $host run "a b")"; code=$?
  if [[ "$out" == "args:run a b" && $code -eq 7 ]]; then ok "$host: forwards arguments and exit code"
  else no "$host: forwards arguments and exit code" "code $code, got: $out"; fi
done

echo "$PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
