#!/usr/bin/env bash
# Tests the freshness gates in the install-script templates.
#
# The templates decide whether to install dependencies and whether to
# regenerate a native project. Those decisions used to be "does the directory
# exist?", which answers yes forever — so a lockfile change built against the
# previous dependency tree and the run reported green. These tests pin the
# replacement: the gates compare what a tree was generated FROM.
#
# The real `npm install` / `expo prebuild` are never run. The gates are
# sourced into a throwaway project with those commands stubbed as recorders,
# so a test asserts on what the script DECIDED to do, in milliseconds.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
EXPO_TEMPLATE="$REPO_ROOT/golem-cli/templates/install-scripts/expo.sh"
DEPS_PARTIAL="$REPO_ROOT/golem-cli/templates/install-scripts/_deps.sh"

PASS=0
FAIL=0

ok() { PASS=$((PASS + 1)); echo "  ok - $1"; }
no() {
  FAIL=$((FAIL + 1))
  echo "  NOT OK - $1"
  [[ -n "${2:-}" ]] && echo "      $2"
}

check_eq() {
  # check_eq <label> <expected> <actual>
  if [[ "$2" == "$3" ]]; then ok "$1"; else no "$1" "expected '$2', got '$3'"; fi
}

# The dependency gate lives in the `{{>deps}}` partial, a plain bash body
# that sources as-is. Expo's prebuild gate stays in the Expo template and is
# cut out of it by its section comment. `ensure_deps` maps the tests' calls
# onto the partial's entry point, which takes the install command.
load_helpers() {
  cat "$DEPS_PARTIAL"
  # shellcheck disable=SC2016 # expanded when sourced, not here
  echo 'ensure_deps() { golem_ensure_deps "$PM_INSTALL"; }'
  if [[ -n "${1:-}" ]]; then
    awk '
      /^# ── prebuild freshness ─/ { grab = 1 }
      grab { print }
      grab && /^ensure_prebuild\(\) \{/ { seen = 1 }
      grab && seen && $0 == "}" { exit }
    ' "$1"
  fi
}

new_project() {
  local dir
  dir=$(mktemp -d)
  printf '{"name":"x"}' > "$dir/package.json"
  printf '{"lockfileVersion":3}' > "$dir/package-lock.json"
  printf '{"expo":{"name":"x"}}' > "$dir/app.json"
  echo "$dir"
}

# Source the expo helpers into a project with recording stubs, run $1, and
# echo what got invoked (one word per action).
run_expo() {
  local dir="$1" script="$2"
  (
    cd "$dir" || exit 1
    # shellcheck disable=SC1090
    source <(load_helpers "$EXPO_TEMPLATE")
    PM_INSTALL="record_install"
    PM_RUNNER="record_prebuild"
    record_install() { echo "install" >> "$dir/actions"; mkdir -p node_modules; }
    # `$PM_RUNNER prebuild --platform ios` → record_prebuild prebuild --platform ios;
    # `$PM_RUNNER config …` prints the resolved config, here from APP_VARIANT.
    record_prebuild() {
      case "$1" in
        config)
          if [[ "${FAKE_CONFIG_FAIL:-}" == always || ( "${FAKE_CONFIG_FAIL:-}" == after-prebuild && -d ios ) ]]; then
            echo "config error: bad plugin" >&2
            return 1
          fi
          printf '{"variant":"%s"}' "${APP_VARIANT:-}" ;;
        *) echo "prebuild:$3" >> "$dir/actions"; mkdir -p "$3" ;;
      esac
    }
    eval "$script"
  )
  cat "$dir/actions" 2>/dev/null | tr '\n' ' ' | sed 's/ $//'
  : > "$dir/actions"
}

echo "expo: dependency freshness"

d=$(new_project)
check_eq "a project with no node_modules installs" \
  "install" "$(run_expo "$d" 'ensure_deps')"
check_eq "an unchanged project installs nothing the second time" \
  "" "$(run_expo "$d" 'ensure_deps')"

printf '{"lockfileVersion":3,"changed":true}' > "$d/package-lock.json"
check_eq "a changed lockfile reinstalls" \
  "install" "$(run_expo "$d" 'ensure_deps')"
check_eq "…and settles again afterwards" \
  "" "$(run_expo "$d" 'ensure_deps')"

printf '{"name":"x","dependencies":{"a":"1"}}' > "$d/package.json"
check_eq "a changed package.json reinstalls" \
  "install" "$(run_expo "$d" 'ensure_deps')"

# Switching package manager must not look unchanged just because the new
# lockfile happens to hash like the old one did.
d2=$(new_project)
run_expo "$d2" 'ensure_deps' > /dev/null
lock_contents=$(cat "$d2/package-lock.json")
rm "$d2/package-lock.json"
printf '%s' "$lock_contents" > "$d2/yarn.lock"
check_eq "swapping lockfile flavour with identical contents reinstalls" \
  "install" "$(run_expo "$d2" 'ensure_deps')"

# Package managers rewrite the lockfile while installing. Stamping the
# pre-install hash would leave the stamp stale the instant it was written,
# reinstalling on every single run.
d_rw=$(new_project)
run_expo_rewriting() {
  local dir="$1"
  (
    cd "$dir" || exit 1
    # shellcheck disable=SC1090
    source <(load_helpers "$EXPO_TEMPLATE")
    PM_INSTALL="record_install"
    record_install() {
      echo "install" >> "$dir/actions"
      mkdir -p node_modules
      # What npm does: normalise the lockfile as part of installing.
      printf '{"lockfileVersion":3,"normalised":true}' > package-lock.json
    }
    ensure_deps
  )
  cat "$dir/actions" 2>/dev/null | tr '\n' ' ' | sed 's/ $//'
  : > "$dir/actions"
}
check_eq "an install that rewrites the lockfile installs once" \
  "install" "$(run_expo_rewriting "$d_rw")"
check_eq "…and does NOT reinstall on the next run" \
  "" "$(run_expo_rewriting "$d_rw")"

# A failed install must not be remembered as done.
d3=$(new_project)
(
  cd "$d3" || exit 1
  # shellcheck disable=SC1090
  source <(load_helpers "$EXPO_TEMPLATE")
  PM_INSTALL="false"
  ensure_deps
) > /dev/null 2>&1
check_eq "a failed install writes no stamp" \
  "absent" "$([[ -f "$d3/node_modules/.golem/deps" ]] && echo present || echo absent)"

# A workspace keeps its lockfile at the repo root, above the app.
outer=$(mktemp -d)
ws="$outer/repo"
mkdir -p "$ws/.git" "$ws/apps/mobile"
printf 'lockfile v1' > "$ws/bun.lock"
printf '{"name":"x"}' > "$ws/apps/mobile/package.json"
run_expo "$ws/apps/mobile" 'ensure_deps' > /dev/null
printf 'lockfile v2' > "$ws/bun.lock"
check_eq "a changed lockfile at the workspace root reinstalls" \
  "install" "$(run_expo "$ws/apps/mobile" 'ensure_deps')"
check_eq "…and settles again afterwards" \
  "" "$(run_expo "$ws/apps/mobile" 'ensure_deps')"
printf 'not ours' > "$outer/bun.lock"
check_eq "a lockfile above the repo root is not the project's" \
  "" "$(run_expo "$ws/apps/mobile" 'ensure_deps')"
rm -rf "$outer"

echo "expo: prebuild freshness"

d4=$(new_project)
check_eq "a missing native project is generated" \
  "prebuild:ios" "$(run_expo "$d4" 'ensure_prebuild ios')"
check_eq "an unchanged project is not regenerated" \
  "" "$(run_expo "$d4" 'ensure_prebuild ios')"

printf '{"lockfileVersion":3,"moved":true}' > "$d4/package-lock.json"
check_eq "a dependency change regenerates the native project" \
  "prebuild:ios" "$(run_expo "$d4" 'ensure_prebuild ios')"

printf '{"expo":{"name":"renamed"}}' > "$d4/app.json"
check_eq "an app config change regenerates it too" \
  "prebuild:ios" "$(run_expo "$d4" 'ensure_prebuild ios')"

check_eq "a config the environment changes regenerates it" \
  "prebuild:ios" "$(APP_VARIANT=test run_expo "$d4" 'ensure_prebuild ios')"
check_eq "…and switching back does too" \
  "prebuild:ios" "$(run_expo "$d4" 'ensure_prebuild ios')"

check_eq "the other platform is tracked separately" \
  "prebuild:android" "$(run_expo "$d4" 'ensure_prebuild android')"
check_eq "…and ios stays settled" \
  "" "$(run_expo "$d4" 'ensure_prebuild ios')"

# An existing directory is NOT proof of freshness — the old gate's whole bug.
d5=$(new_project)
mkdir -p "$d5/ios"
check_eq "an existing but unstamped native project is regenerated" \
  "prebuild:ios" "$(run_expo "$d5" 'ensure_prebuild ios')"

# Wiping node_modules takes the prebuild stamp with it, so the native project
# is regenerated rather than trusted against a dependency tree that is gone.
rm -rf "$d5/node_modules"
check_eq "a dependency wipe re-triggers prebuild" \
  "prebuild:ios" "$(run_expo "$d5" 'ensure_prebuild ios')"

# A config that fails to load fails the prebuild, with expo's own error shown.
d6=$(new_project)
out=$(FAKE_CONFIG_FAIL=always run_expo "$d6" 'ensure_prebuild ios 2>&1 || echo "failed"')
check_eq "a broken app config fails prebuild and shows why" \
  "yes" "$(grep -q 'config error: bad plugin' <<< "$out" && grep -q failed <<< "$out" && echo yes)"
out=$(FAKE_CONFIG_FAIL=after-prebuild run_expo "$d6" 'ensure_prebuild ios 2>/dev/null || echo "failed"')
check_eq "a config that breaks after prebuild fails it, stamping nothing" \
  "failed prebuild:ios" "$(tr '\n' ' ' <<< "$out" | sed 's/ $//')"
check_eq "…so the next run generates it again" \
  "prebuild:ios" "$(run_expo "$d6" 'ensure_prebuild ios')"

echo "expo: Sentry upload"

# The template's Sentry section, run with $1 as SENTRY_AUTH_TOKEN and $2 as
# SENTRY_DISABLE_AUTO_UPLOAD (empty: unset); echoes the resulting setting.
sentry_upload() {
  (
    unset SENTRY_AUTH_TOKEN SENTRY_DISABLE_AUTO_UPLOAD
    [[ -n "$1" ]] && export SENTRY_AUTH_TOKEN="$1"
    [[ -n "$2" ]] && export SENTRY_DISABLE_AUTO_UPLOAD="$2"
    # shellcheck disable=SC1090
    source <(awk '/^# ── Sentry ─/ { grab = 1 } grab { print } grab && /^fi$/ { exit }' "$EXPO_TEMPLATE")
    bash -c 'echo "${SENTRY_DISABLE_AUTO_UPLOAD:-unset}"'
  )
}
check_eq "with no token, the upload is off" "true" "$(sentry_upload "" "")"
check_eq "with a token, the upload is left alone" "unset" "$(sentry_upload "tok" "")"
check_eq "a setting of the user's own wins" "false" "$(sentry_upload "" "false")"

echo "tauri: dependency freshness"

run_tauri() {
  local dir="$1" pm="$2"
  (
    cd "$dir" || exit 1
    # shellcheck disable=SC1090
    source <(load_helpers)
    PM_INSTALL="$pm"
    record_install() { echo "install" >> "$dir/actions"; mkdir -p node_modules; }
    ensure_deps
  )
  cat "$dir/actions" 2>/dev/null | tr '\n' ' ' | sed 's/ $//'
  : > "$dir/actions"
}

d6=$(new_project)
check_eq "a tauri project installs when nothing is installed" \
  "install" "$(run_tauri "$d6" record_install)"
check_eq "…and not again when unchanged" \
  "" "$(run_tauri "$d6" record_install)"
printf '{"lockfileVersion":3,"bumped":true}' > "$d6/package-lock.json"
check_eq "a changed lockfile reinstalls" \
  "install" "$(run_tauri "$d6" record_install)"

# A Tauri app with no JS frontend has nothing to install; the scaffolder
# leaves PM_INSTALL empty and the script must not guess.
d7=$(new_project)
check_eq "an empty PM_INSTALL installs nothing" \
  "" "$(run_tauri "$d7" "")"

d8=$(mktemp -d)
check_eq "a project with no package.json installs nothing" \
  "" "$(run_tauri "$d8" record_install)"

echo
echo "$PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
