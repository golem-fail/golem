#!/usr/bin/env bash
# Tests scripts/check-public-data.sh, which backs a required status check and
# the pre-push hook: a gap lets a private domain or address reach the public
# history, where only a rewrite removes it; a false positive blocks every PR.
#
# Run directly or via `cargo t` (golem-cli/tests/public_data_check.rs).

set -uo pipefail

SCRIPT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/check-public-data.sh"
# shellcheck disable=SC1090
source "$SCRIPT"
# A small allowlist of its own, so the cases can use reserved names only:
# this file is checked like any other, and a registrable domain in it would
# be a real one.
ALLOWLIST="$(mktemp)"
cat > "$ALLOWLIST" <<'LIST'
[reserved]
example.com
allowed.example
*.test
*.invalid
localhost
[project]
golem.fail
users.noreply.github.com
[links]
github.com
apple.com
[agent-coauthors]
agent@agents.example
LIST
export ALLOWLIST
PASS=0
FAIL=0
# No private denylist unless a case sets one.
export GOLEM_DENYLIST=/nonexistent

ok() { PASS=$((PASS + 1)); echo "  ok - $1"; }
no() {
  FAIL=$((FAIL + 1))
  echo "  NOT OK - $1"
  [[ -n "${2:-}" ]] && echo "      $2"
}

# clean <label> <text>: the text passes.
clean() {
  local out
  if out=$(check_public_data text test <<< "$2" 2>&1); then ok "$1"; else no "$1" "expected clean, got: $out"; fi
}

# flags <label> <text> <token>: the text fails, naming <token>.
flags() {
  local out
  if out=$(check_public_data text test <<< "$2" 2>&1); then
    no "$1" "expected a finding for $3"
  elif [[ "$out" != *"$3"* ]]; then
    no "$1" "finding does not name $3: $out"
  else
    ok "$1"
  fi
}

echo "domains"
clean "allowed names" "Open https://staging.allowed.example as user@example.com in com.example.app"
clean "reserved TLDs" "api.test and shop.example and x.invalid and localhost"
clean "our domain" "Docs at https://golem.fail/docs"
clean "a subdomain of an allowed domain" "See https://api.github.com/repos and https://developer.apple.com"
clean "a platform identifier" "XCUIApplication(bundleIdentifier: \"com.apple.springboard\")"
clean "a GitHub no-reply address" "Signed-off-by: R <12997844+someone@users.noreply.github.com>"
flags "a URL on another domain" "the page at https://staging.private.example/login" "staging.private.example"
flags "an email address on another domain" "mail admin@private.example" "admin@private.example"
flags "a bare host name" "deployed to shop.example.org today" "shop.example.org"
flags "a bundle id" "let shop = app(\"org.example.mobile.ios\")" "org.example.mobile.ios"
flags "a lookalike of an allowed domain" "https://github.com.evil.example/x" "github.com.evil.example"
flags "a templated address" 'input = "${user}@private.example"' '${user}@private.example'

echo "not domains"
clean "an image named for its scale" "icon-76@2x.png and launch@3x.jpg"
clean "code that reads like a host" "ctx.dev and self.app and std.io and java.io.File and config.version"
clean "a file name" "edit Cargo.toml and README.md"

echo "co-authors"
clean "a coding agent's trailer" "Co-Authored-By: Agent 5 <agent@agents.example>"
clean "a trailer in any case" "co-authored-by: agent <agent@agents.example>"
flags "a person's work address in a trailer" "Co-authored-by: Bob <bob@private.example>" "bob@private.example"
flags "an agent's address outside a trailer" "mail agent@agents.example" "agent@agents.example"

echo "denylist"
deny="$(mktemp)"
printf '# private terms\nSecretCo\n' > "$deny"
out=$(GOLEM_DENYLIST="$deny" check_public_data text test <<< "tested on the secretco app" 2>&1) \
  && no "a denylisted term" "expected a finding" \
  || { [[ "$out" == *"denylisted term"* ]] && ok "a denylisted term, in any case" || no "a denylisted term" "$out"; }
GOLEM_DENYLIST="$deny" check_public_data text test <<< "a clean line" >/dev/null 2>&1 \
  && ok "no denylisted term" || no "no denylisted term" "expected clean"
rm -f "$deny"

echo "commits"
repo="$(mktemp -d)"
(
  cd "$repo" || exit 1
  git init -q
  git config user.name T
  git config user.email "1+t@users.noreply.github.com"
  git config commit.gpgsign false
  mkdir .github
  cp "$ALLOWLIST" .github/allowed-domains.txt
  echo base > f.txt && git add -A && git commit -qm base
) || no "test repo" "could not create it"
base="$(git -C "$repo" rev-parse HEAD)"
range_of() { (cd "$repo" && ALLOWLIST="$repo/.github/allowed-domains.txt" check_public_data range "$base" HEAD 2>&1); }
reset_repo() { git -C "$repo" reset -q --hard "$base"; }

commit() { (cd "$repo" && git add -A && git commit -q "$@"); }

echo "see https://example.com" >> "$repo/f.txt"; commit -m "clean change" -m "Signed-off-by: T <1+t@users.noreply.github.com>"
out=$(range_of) && ok "a clean commit" || no "a clean commit" "$out"
reset_repo

echo "see https://staging.private.example" >> "$repo/f.txt"; commit -m "add a link"
out=$(range_of); [[ "$out" == *"f.txt: https://staging.private.example"* ]] && ok "an added line names its file" || no "an added line names its file" "$out"
reset_repo

echo "url = \"https://registry.private.example/x\"" > "$repo/Cargo.lock"; commit -m "lock"
out=$(range_of) && ok "a lock file is skipped" || no "a lock file is skipped" "$out"
reset_repo

echo "private.example" >> "$repo/.github/allowed-domains.txt"; commit -m "allow a domain"
out=$(range_of) && ok "the allowlist itself is skipped" || no "the allowlist itself is skipped" "$out"
reset_repo

echo x >> "$repo/f.txt"; commit -m "deploy to https://staging.private.example"
out=$(range_of); [[ "$out" == *"message: https://staging.private.example"* ]] && ok "a commit message" || no "a commit message" "$out"
reset_repo

echo x >> "$repo/f.txt"; commit --author "T <t@private.example>" -m "work address"
out=$(range_of); [[ "$out" == *"author: t@private.example is not a GitHub no-reply address"* ]] && ok "an author address" || no "an author address" "$out"
reset_repo

echo x >> "$repo/f.txt"; commit -m "sign" -m "Signed-off-by: T <t@private.example>"
out=$(range_of); [[ "$out" == *"Signed-off-by: t@private.example is not a GitHub no-reply address"* ]] && ok "a sign-off address" || no "a sign-off address" "$out"
reset_repo

echo x >> "$repo/f.txt"; commit -m "with an agent" -m "Co-Authored-By: Agent <agent@agents.example>"
out=$(range_of) && ok "an agent co-author is fine" || no "an agent co-author is fine" "$out"
rm -rf "$repo" "$ALLOWLIST"

echo
echo "$PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
