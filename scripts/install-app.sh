#!/usr/bin/env bash
# golem-install-script: tauri a39f33dd60e0600b
# SPDX-License-Identifier: MIT-0
# golem install script — Tauri mobile
#
# Invoked by golem before each flow to build and install a Tauri mobile
# app onto a target simulator/emulator or physical device.
# Runs from the project root.
#
# Args:
#   $1 = platform ("ios" or "android")
#   $2 = device UDID (iOS) or serial (Android)
#   $3 = bundle id (from [[flow.apps]] bundle)
#   $4 = "install-only" to skip the build and reuse the previous artifact,
#        or empty for full build+install (default).
#        Golem currently always passes empty; the flag is supported for manual
#        dev-iteration and for a future golem-side build-once optimisation
#        (see roadmap: "Install Cache: Build-Once, Install-to-Many").
#
# Environment (template config — set via [[apps]] install_env or the shell):
#   BUILD_TYPE           = "debug" (default) | "release"
#                          release on Android needs a signingConfig in
#                          src-tauri/gen/android; Android installs only signed APKs.
#   TAURI_BUILD_CONFIG   = passed to `tauri … build --config` (JSON, or a path
#                          to a config file merged over tauri.conf.json)
#   TAURI_BUILD_FEATURES = passed to `tauri … build --features` (comma-separated)
#
# Exit 0 on success; nonzero on failure (stderr surfaces to golem).

set -euo pipefail

PLATFORM="${1:?platform required}"
DEVICE_ID="${2:?device id required}"
BUNDLE_ID="${3:?bundle id required}"
MODE="${4:-}"   # empty | install-only

# Project config — yours to edit. `golem install-script --upgrade` keeps the
# lines between the golem:config markers and replaces the rest of this file
# with the current template; the settings below the block read the environment.
# >>> golem:config
TAURI_DIR="test-app"               # path to Tauri project (contains src-tauri/)
IOS_SCHEME="app_iOS"             # iOS scheme name
TAURI_CMD="cargo tauri"               # tauri CLI runner (npx/yarn/pnpm/bun/cargo tauri)
PM_INSTALL="npm install"             # dependency install: npm install | yarn | pnpm install | bun install
# <<< golem:config

BUILD_TYPE="${BUILD_TYPE:-debug}"
TAURI_BUILD_CONFIG="${TAURI_BUILD_CONFIG:-}"
TAURI_BUILD_FEATURES="${TAURI_BUILD_FEATURES:-}"

# `tauri … build` defaults to release; --debug selects debug.
TAURI_BUILD_ARGS=()
case "$BUILD_TYPE" in
  debug)   TAURI_BUILD_ARGS+=(--debug) ;;
  release) ;;
  *)
    echo "error: unknown BUILD_TYPE='$BUILD_TYPE' (expected 'debug' or 'release')" >&2
    exit 1
    ;;
esac
if [[ -n "$TAURI_BUILD_CONFIG" ]]; then TAURI_BUILD_ARGS+=(--config "$TAURI_BUILD_CONFIG"); fi
if [[ -n "$TAURI_BUILD_FEATURES" ]]; then TAURI_BUILD_ARGS+=(--features "$TAURI_BUILD_FEATURES"); fi

cd "$TAURI_DIR"

# ── shared helpers (spliced in by `golem install-script`) ───────────

# Hooks: functions the config block may define. golem_pre_build runs after
# the dependencies install and before the app builds (not for install-only);
# golem_post_install runs after the app is installed. Each gets the script's
# arguments. A failing hook fails the install: `set -e` applies inside it.
GOLEM_SCRIPT_ARGS=("$@")
golem_hook() {
  local hook="golem_$1"
  declare -F "$hook" >/dev/null || return 0
  echo "$hook..." >&2
  "$hook" "${GOLEM_SCRIPT_ARGS[@]}" 1>&2
}

# Seconds-since-epoch mtime of a path. BSD and GNU `stat` disagree on the
# flag, and a stale-artifact guard is useless if the call aborts — which is
# what a bare `stat -f %m` does everywhere that isn't macOS.
#
# Probed once into an array rather than tried-and-fallen-back per call:
# GNU `stat -f` is --file-system, so it can print something for the file
# before failing on the format operand, and `A || B` in a command
# substitution would capture both halves as one corrupt number.
if stat -c %Y . >/dev/null 2>&1; then
  GOLEM_STAT=(stat -c %Y)     # GNU coreutils
else
  GOLEM_STAT=(stat -f %m)     # BSD / macOS
fi
golem_mtime() {
  "${GOLEM_STAT[@]}" "$1"
}

# Fail when $1 was not written at or after $2 (seconds since epoch, taken
# before the build started). A build step that fails quietly leaves the
# previous artifact in place, and installing it would test old code.
golem_require_fresh() {
  local m
  m=$(golem_mtime "$1")
  if (( m < $2 )); then
    echo "error: $1 was not refreshed by this build (mtime $m < build start $2);" >&2
    echo "       refusing to install a stale artifact." >&2
    return 1
  fi
}

# True when $1 is the UDID of a simulator (not a physical device).
#
# Matched against the "udid" field only, never a bare quoted string anywhere
# in the JSON. Captured, not piped into `grep -q`: grep exits at the first
# match, a large device list then takes SIGPIPE, and under pipefail that
# reads as "not a simulator".
golem_is_simulator() {
  local json
  json=$(xcrun simctl list devices --json 2>/dev/null) || return 1
  grep -Eq "\"udid\"[[:space:]]*:[[:space:]]*\"$1\"" <<<"$json"
}

# Newest (by mtime) of the paths `find "$@"` prints; prints nothing when
# there is no match or the search root is missing.
#
# Not `find … -print -quit` (whichever match the filesystem lists first) and
# not `ls -t | head` (SIGPIPE under pipefail). A missing root must yield an
# empty result rather than a nonzero exit: as an assignment's command
# substitution it would kill the script under `set -e` before the caller's
# own "no artifact" error could name the problem.
golem_newest() {
  local best="" best_m=0 p m
  while IFS= read -r p; do
    m=$(golem_mtime "$p")
    if (( m > best_m )); then best="$p"; best_m="$m"; fi
  done < <(find "$@" 2>/dev/null || true)
  printf '%s' "$best"
}

# Newest installable APK under $1. $2 optionally narrows it to one variant
# directory as AGP lays them out (`release`, `free/debug`), so a flavor or
# buildType build is never mixed up with another one left behind.
# Test APKs and unsigned release APKs are never installable, so never picked.
golem_pick_apk() {
  local dir="$1" variant="${2:-}"
  local filter=(-name '*.apk' ! -name '*-androidTest.apk' ! -name '*-unsigned.apk')
  if [[ -n "$variant" ]]; then filter+=(-path "*/$variant/*"); fi
  golem_newest "$dir" -type f "${filter[@]}"
}

# Report on stderr why `golem_pick_apk "$1"` found nothing. An unsigned
# release APK is the common case, and "no APK found" would send the reader
# looking for a build that did run.
golem_no_apk_error() {
  if [[ -n "$(golem_newest "$1" -type f -name '*-unsigned.apk')" ]]; then
    echo "error: $1 holds only unsigned APKs, and Android installs only signed ones." >&2
    echo "       Add a release signingConfig to the Gradle project, or build debug." >&2
  else
    echo "error: no APK found under $1 (build may have been skipped — re-run without install-only)" >&2
  fi
}

# Newest .app bundle at most $2 (default 1) levels under $1. Never one
# nested inside another bundle (an App Clip or watch app): those are not
# what gets installed, and their mtimes are not ordered against the outer one.
golem_pick_app() {
  golem_newest "$1" -maxdepth "${2:-1}" -name '*.app' -type d -prune
}

# ── JS dependency freshness (spliced in by `golem install-script`) ──
# A gate that asks "does node_modules exist?" answers yes forever: after a
# lockfile change the build is redone against the PREVIOUS dependency tree,
# and the run reports green. golem's install cache can't catch this — it
# correctly reports a rebuild, and the thing being rebuilt is stale.
#
# So each generated tree records what it was generated FROM, and the gate
# compares that instead of merely checking for existence.
#
# Stamps live under node_modules: it is already ignored by every project's
# VCS, so nothing appears in `git status`, and a wipe (`npm ci`, `rm -rf
# node_modules`) takes the stamps with it.
GOLEM_STAMP_DIR="node_modules/.golem"

# Inputs that decide whether the installed dependency tree is current. Every
# lockfile flavour is listed rather than just this project's, so the stamp
# stays correct if the package manager is switched.
GOLEM_DEP_INPUTS=(package.json package-lock.json yarn.lock pnpm-lock.yaml bun.lockb bun.lock)

# A workspace keeps its lockfile at the repo root, above the project: add the
# lockfiles of each folder up to the nearest one holding `.git`. Outside a
# repo, only the parent's: a lockfile further up (in a home folder, say)
# belongs to something else.
golem_add_workspace_lockfiles() {
  local dir root f
  dir=$(pwd -P)
  root="$dir"
  until [[ -e "$root/.git" || -z "$root" ]]; do root="${root%/*}"; done
  [[ -n "$root" ]] || root="${dir%/*}"
  while [[ "$dir" != "$root" && -n "$dir" ]]; do
    dir="${dir%/*}"
    for f in package-lock.json yarn.lock pnpm-lock.yaml bun.lockb bun.lock; do
      if [[ -f "$dir/$f" ]]; then GOLEM_DEP_INPUTS+=("$dir/$f"); fi
    done
  done
  return 0
}
golem_add_workspace_lockfiles

# Hash of the named files, in order. A file's NAME is hashed alongside its
# contents so that swapping one lockfile flavour for an identical-looking
# other still counts as a change. Missing files contribute nothing.
golem_hash() {
  local f
  for f in "$@"; do
    if [[ -f "$f" ]]; then printf '%s\n' "$f"; cat "$f"; fi
  done | shasum | cut -d' ' -f1
}

# True when stamp $1 is absent or records something other than $2.
golem_stale() {
  local stamp="$GOLEM_STAMP_DIR/$1"
  [[ -f "$stamp" ]] || return 0
  [[ "$(cat "$stamp" 2>/dev/null)" != "$2" ]]
}

# Record $2 as stamp $1. Every caller guards the preceding command with
# `|| return 1` rather than leaning on `set -e`: a stamp written after a
# failed install would remember the failure as done and skip the retry, and
# these templates are meant to be edited after scaffolding.
golem_stamp() {
  mkdir -p "$GOLEM_STAMP_DIR"
  printf '%s' "$2" > "$GOLEM_STAMP_DIR/$1"
}

# Install JS dependencies with the command $1 (`npm install`, `yarn`, …)
# when the inputs have moved since the last install. Does nothing when $1 is
# empty or there is no package.json: a project with no JS has nothing to
# install, and guessing would be worse than doing nothing.
golem_ensure_deps() {
  local pm_install="$1" want
  [[ -n "$pm_install" ]] || return 0
  [[ -f package.json ]] || return 0
  want=$(golem_hash "${GOLEM_DEP_INPUTS[@]}")
  if [[ -d node_modules ]] && ! golem_stale deps "$want"; then
    return 0
  fi
  echo "installing JS dependencies (dependency inputs changed)..." >&2
  $pm_install 1>&2 || return 1
  # Re-hash AFTER the install: package managers rewrite the lockfile as
  # part of installing, so stamping the pre-install hash would leave the
  # stamp stale the moment it was written and reinstall on every run.
  golem_stamp deps "$(golem_hash "${GOLEM_DEP_INPUTS[@]}")"
}

# Tauri builds the frontend through `beforeBuildCommand` in tauri.conf.json,
# which runs the project's own build script and never installs dependencies.
# `install-only` reuses the previous artifact and runs no build, so there is
# nothing for fresh dependencies to feed into.
if [[ "$MODE" != "install-only" ]]; then
  golem_ensure_deps "$PM_INSTALL"
  golem_hook pre_build
fi

case "$PLATFORM" in
  ios)
    # Detect simulator vs physical device.
    IS_SIMULATOR=0
    if golem_is_simulator "$DEVICE_ID"; then
      IS_SIMULATOR=1
    fi

    if [[ "$MODE" != "install-only" ]]; then
      BUILD_START_TS=$(date +%s)
      echo "building Tauri iOS ($BUILD_TYPE) for $DEVICE_ID..." >&2
      # Clear prior build artifacts. The rename step that tauri-cli does
      # at the end of `ios build` fails with "Directory not empty" if the
      # target-arch dir already exists from a prior run — and the failure
      # is silent under `set +e`. When that happens the .app we pick up
      # below is whatever stale tree was left behind, leading to weeks-
      # old bundles being installed without warning.
      rm -rf src-tauri/gen/apple/build/*.xcarchive
      rm -rf src-tauri/gen/apple/build/arm64-sim
      rm -rf src-tauri/gen/apple/build/x86_64
      rm -rf src-tauri/gen/apple/build/aarch64
      # Tauri 2.x iOS targets: aarch64-sim / x86_64 / aarch64.
      # Known bug: tauri-cli 2.10 + Xcode 26 exits nonzero on a post-archive
      # rename step even after producing a valid signed .app. That ONE
      # failure is tolerated below; every other nonzero exit is fatal.
      #
      # `tee` rather than plain redirection: the log is needed to tell the
      # tolerated failure from the rest, and swallowing a multi-minute
      # build's output until it finishes would be a bad trade for it.
      TAURI_LOG=$(mktemp)
      trap 'rm -f "$TAURI_LOG"' EXIT
      tauri_ios_build() {
        local target=aarch64
        if [[ "$IS_SIMULATOR" == "1" ]]; then
          if [[ "$(uname -m)" == "x86_64" ]]; then target=x86_64; else target=aarch64-sim; fi
        fi
        # The `+` expansion: bash < 4.4 calls an empty array unbound under
        # `set -u`, and a release build with no config passes no flags.
        $TAURI_CMD ios build ${TAURI_BUILD_ARGS[@]+"${TAURI_BUILD_ARGS[@]}"} --target "$target"
      }
      set +e
      tauri_ios_build 2>&1 | tee "$TAURI_LOG" >&2
      # PIPESTATUS, not $? — $? is tee's status and is always 0.
      TAURI_EXIT=${PIPESTATUS[0]}
      set -e

      # Fail fast on anything that isn't the known rename bug. Accepting
      # every nonzero exit meant a real build failure continued to the
      # install step and reported whatever .app happened to be lying
      # around.
      if [[ "$TAURI_EXIT" -ne 0 ]]; then
        if grep -qF 'failed to rename app' "$TAURI_LOG" \
           && grep -qF 'Directory not empty' "$TAURI_LOG"; then
          echo "warning: tolerated the known tauri-cli rename failure (exit $TAURI_EXIT)" >&2
        else
          echo "error: tauri ios build exited $TAURI_EXIT, and not with the known" >&2
          echo "       'failed to rename app ... Directory not empty' bug. See the build" >&2
          echo "       output above." >&2
          exit 1
        fi
      fi
    else
      echo "install-only: reusing prior build for $DEVICE_ID" >&2
      TAURI_EXIT=0
    fi

    # Find produced .app. Prefer the per-arch target dir (the canonical
    # output) over the xcarchive copy — when the rename succeeded both
    # exist with the same content, but when it failed the xcarchive copy
    # may be a stale or empty shell.
    if [[ "$IS_SIMULATOR" == "1" ]]; then
      HOST_ARCH=$(uname -m)
      if [[ "$HOST_ARCH" == "x86_64" ]]; then
        TARGET_DIR="src-tauri/gen/apple/build/x86_64"
      else
        TARGET_DIR="src-tauri/gen/apple/build/arm64-sim"
      fi
    else
      TARGET_DIR="src-tauri/gen/apple/build/aarch64"
    fi
    APP_PATH=$(golem_pick_app "$TARGET_DIR" 2)
    if [[ -z "$APP_PATH" ]]; then
      APP_PATH=$(golem_pick_app src-tauri/gen/apple/build 5)
    fi
    if [[ -z "$APP_PATH" || ! -f "$APP_PATH/Info.plist" ]]; then
      echo "error: tauri build failed (exit $TAURI_EXIT) and no valid .app was produced" >&2
      exit 1
    fi
    # Guard against silent stale-bundle installs: if we ran the build
    # (not install-only) the .app must have been written during this run.
    # Picking up a months-old .app because the rename-step failed silently
    # is what bit us for weeks; this turns it into a loud failure.
    if [[ "$MODE" != "install-only" ]]; then
      if ! golem_require_fresh "$APP_PATH" "$BUILD_START_TS"; then
        echo "       The tauri-cli rename likely failed." >&2
        exit 1
      fi
      APP_MTIME=$(golem_mtime "$APP_PATH")
    fi
    # Web-asset freshness. The bundle is compressed into the Rust binary:
    # a unique string placed in the frontend source appears in the built
    # assets and NOWHERE in the produced .app, so the .app cannot be
    # searched for what it embedded. The inputs are checkable instead —
    # the assets must exist, must have been rebuilt by THIS run, and the
    # .app must be newer than them. That covers a fresh-looking .app built
    # from empty or stale assets without claiming to see inside the blob.
    if [[ "$MODE" != "install-only" ]]; then
      # Same source of truth Tauri itself uses, so no second place to
      # configure. `frontendDist` is relative to src-tauri.
      FRONTEND_DIST=$(sed -n 's/.*"frontendDist"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
        src-tauri/tauri.conf.json 2>/dev/null | head -1)
      DIST_DIR="src-tauri/$FRONTEND_DIST"
      if [[ -z "$FRONTEND_DIST" || ! -d "$DIST_DIR" ]]; then
        # A dev-URL or asset-protocol config has no directory to check.
        # Skipping loudly beats hard-failing a project shape that is valid.
        echo "note: no frontendDist directory to verify; skipping the web-asset check" >&2
      else
        if [[ ! -s "$DIST_DIR/index.html" ]]; then
          echo "error: $DIST_DIR/index.html is missing or empty — the .app was built" >&2
          echo "       around an empty web bundle and would install a blank app." >&2
          exit 1
        fi
        # A plain `[[ … ]] && VAR=…` here is a trap: as the loop body's last
        # command it returns 1 whenever the condition is false, and `set -e`
        # then kills the script with no output. Whether that happened
        # depended on `find`'s ordering, so it passed on macOS and failed on
        # Linux. `if` has no such status.
        DIST_NEWEST=0
        while IFS= read -r f; do
          m=$(golem_mtime "$f")
          if (( m > DIST_NEWEST )); then DIST_NEWEST="$m"; fi
        done < <(find "$DIST_DIR" -type f)
        if (( DIST_NEWEST == 0 )) || (( DIST_NEWEST < BUILD_START_TS )); then
          echo "error: no file under $DIST_DIR was written by this build (newest $DIST_NEWEST" >&2
          echo "       < build start $BUILD_START_TS). beforeBuildCommand did not re-run, so the" >&2
          echo "       .app embeds whatever the previous build left behind." >&2
          exit 1
        fi
        if (( APP_MTIME < DIST_NEWEST )); then
          echo "error: .app at $APP_PATH (mtime $APP_MTIME) predates the web assets it should" >&2
          echo "       embed (newest $DIST_NEWEST) — it was linked before they were written." >&2
          exit 1
        fi
      fi
    fi

    if [[ "$IS_SIMULATOR" == "1" ]]; then
      xcrun simctl install "$DEVICE_ID" "$APP_PATH" 1>&2
    elif xcrun devicectl --version >/dev/null 2>&1; then
      xcrun devicectl device install app --device "$DEVICE_ID" "$APP_PATH" 1>&2
    elif command -v ios-deploy >/dev/null 2>&1; then
      ios-deploy --id "$DEVICE_ID" --bundle "$APP_PATH" --no-wifi 1>&2
    else
      echo "error: need Xcode 15+ (devicectl) or ios-deploy for physical devices" >&2
      exit 1
    fi
    ;;
  android)
    APK_DIR="src-tauri/gen/android/app/build/outputs/apk"
    if [[ "$MODE" != "install-only" ]]; then
      BUILD_START_TS=$(date +%s)
      echo "building Tauri Android ($BUILD_TYPE)..." >&2
      # Gradle leaves an up-to-date APK unwritten, which the freshness guard
      # below cannot tell from a stale one. Removing the outputs makes every
      # build write its APK, at the cost of re-running only the packaging.
      rm -rf "$APK_DIR"
      # Tauri produces a universal APK by default; build without installing.
      $TAURI_CMD android build ${TAURI_BUILD_ARGS[@]+"${TAURI_BUILD_ARGS[@]}"} --apk 1>&2
    else
      echo "install-only: reusing prior APK for $DEVICE_ID" >&2
    fi

    APK=$(golem_pick_apk "$APK_DIR" "$BUILD_TYPE")
    if [[ -z "$APK" ]]; then
      golem_no_apk_error "$APK_DIR"
      exit 1
    fi
    if [[ "$MODE" != "install-only" ]]; then
      golem_require_fresh "$APK" "$BUILD_START_TS" || exit 1
    fi
    adb -s "$DEVICE_ID" install -r "$APK" 1>&2
    ;;
  *)
    echo "error: unknown platform $PLATFORM" >&2
    exit 1
    ;;
esac

golem_hook post_install

echo "installed $BUNDLE_ID on $DEVICE_ID" >&2
