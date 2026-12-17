#!/usr/bin/env bash
# golem-install-script: expo c67d7c7e7ad39086
# SPDX-License-Identifier: MIT-0
# golem install script — Expo / React Native (local build + EAS cloud)
#
# Invoked by golem before each flow to build and install an Expo app onto a
# target simulator/emulator or physical device. Runs from the project root.
#
# Args:
#   $1 = platform ("ios" or "android")
#   $2 = device UDID (iOS) or serial (Android)
#   $3 = bundle id (from [[flow.apps]] bundle)
#   $4 = "install-only" to skip the build and reuse the previous artifact,
#        or empty for full build+install (default).
#
# Environment:
#   Template config (set via [[apps]] install_env, the shell, or the
#   golem:config block below):
#     EXPO_BUILD_MODE = "local" (default) | "eas"
#         local: `expo prebuild` + a Release native build (embeds the JS bundle,
#                so the app runs offline with no Metro). Fully local, no account.
#         eas:   build in the cloud via EAS, download the artifact, install it.
#     EXPO_BUILD_CONFIGURATION = "Release" (default) | "Debug"
#                       for a local build. Debug loads its JS from a dev
#                       server, for `golem run --dev`; with expo-dev-client
#                       it is a dev client.
#     EAS_PROFILE     = EAS build profile for cloud builds (default "preview").
#                       For a simulator or emulator: not a dev client
#                       ("developmentClient": false), with "ios": {
#                       "simulator": true } and "android": { "buildType": "apk" }.
#                       Under `golem run --dev`, a development profile instead.
#     EAS_MATCH       = which finished EAS build to reuse:
#         commit (default): one built from the commit checked out here
#         fingerprint:  one with this code's native fingerprint
#                       (`eas fingerprint:generate`). The build's JS bundle may
#                       be older: only for apps that get their JS from EAS Update
#         latest:       the newest on the profile, whatever it was built from
#                       No match starts a cloud build.
#     LOCAL_MATCH     = which local build to reuse (needs `updates = "expo"`):
#         none (default): build every time
#         fingerprint:  keep the last local build while this code's runtime
#                       version (its native fingerprint) is unchanged, and
#                       give it the checkout's JS as an update. A JS-only
#                       change then installs in seconds instead of building
#     EXPO_TOKEN      = Expo access token, for CI; locally `eas login` will do
#     DERIVED_DATA    = iOS xcodebuild derived-data dir (default ./build/DerivedData)
#     SENTRY_DISABLE_AUTO_UPLOAD = "true" by default when SENTRY_AUTH_TOKEN is
#                       unset, so a Release build doesn't fail uploading
#                       source maps with no token
#   golem builtins (golem injects these; the GOLEM_ prefix is reserved for them):
#     GOLEM_REBUILD   = "1" under `golem run --rebuild`; the EAS branch forces a
#                       fresh build then instead of reusing a matching one.
#     GOLEM_UPDATES_DIR = set for an app with `updates = "expo"` in golem.toml.
#                       After installing, the script exports the checkout's JS
#                       there (`expo export`, one folder per platform), with the
#                       environment the build had, and golem serves it to the
#                       app as an update.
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
EXPO_DIR="test-app-e"           # path to the Expo project (contains app.json)
PM_RUNNER="npx expo"         # expo CLI runner: npx expo | yarn expo | pnpm expo | bunx expo
PM_INSTALL="npm install"       # dependency install: npm install | yarn | pnpm install | bun install
IOS_SCHEME=""       # iOS scheme; empty: read from the prebuilt project
# <<< golem:config

BUILD_MODE="${EXPO_BUILD_MODE:-local}"
CONFIGURATION="${EXPO_BUILD_CONFIGURATION:-Release}"
case "$CONFIGURATION" in
  Release) GRADLE_VARIANT=release ;;
  Debug)   GRADLE_VARIANT=debug ;;
  *)
    echo "error: unknown EXPO_BUILD_CONFIGURATION='$CONFIGURATION' (expected 'Release' or 'Debug')" >&2
    exit 1
    ;;
esac
EAS_PROFILE="${EAS_PROFILE:-preview}"
EAS_MATCH="${EAS_MATCH:-commit}"
LOCAL_MATCH="${LOCAL_MATCH:-none}"
case "$LOCAL_MATCH" in
  none) ;;
  fingerprint)
    if [[ -z "${GOLEM_UPDATES_DIR:-}" ]]; then
      echo "error: LOCAL_MATCH=fingerprint needs updates = \"expo\" on the app in golem.toml: a reused build runs the JS it was built with otherwise" >&2
      exit 1
    fi
    ;;
  *)
    echo "error: unknown LOCAL_MATCH='$LOCAL_MATCH' (expected 'none' or 'fingerprint')" >&2
    exit 1
    ;;
esac
GOLEM_REBUILD="${GOLEM_REBUILD:-0}"
DERIVED_DATA="${DERIVED_DATA:-./build/DerivedData}"

# ── Sentry ──────────────────────────────────────────────────────────
# A token in sentry.properties isn't seen here: with one, set
# SENTRY_DISABLE_AUTO_UPLOAD=false to keep uploading.
if [[ -z "${SENTRY_AUTH_TOKEN:-}" ]]; then
  export SENTRY_DISABLE_AUTO_UPLOAD="${SENTRY_DISABLE_AUTO_UPLOAD:-true}"
fi

cd "$EXPO_DIR"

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

# ── prebuild freshness ──────────────────────────────────────────────
# Prebuild depends on the dependency inputs plus the Expo config, which is
# what decides the shape of the generated native project. Its stamps live
# beside the deps stamp, so a dependency wipe takes them too, and prebuild
# re-runs rather than trusting a project generated from a tree that is gone.
GOLEM_PREBUILD_INPUTS=("${GOLEM_DEP_INPUTS[@]}" app.json app.config.js app.config.ts)

# The config files, and the config they resolve to: an app.config.js that
# reads the environment (APP_VARIANT, EAS_BUILD_PROFILE) resolves to another
# native project without any file changing.
prebuild_hash() {
  local resolved
  resolved=$($PM_RUNNER config --type public --json) || {
    echo "error: expo config failed, so the app config could not be read" >&2
    return 1
  }
  { golem_hash "${GOLEM_PREBUILD_INPUTS[@]}"; printf '%s' "$resolved"; } | shasum | cut -d' ' -f1
}

# ── shared install helpers ──────────────────────────────────────────
install_ios_artifact() {
  local app="$1"
  if [[ -z "$app" || ! -e "$app" ]]; then
    echo "error: no .app to install (build may have been skipped — re-run without install-only)" >&2
    exit 1
  fi
  if golem_is_simulator "$DEVICE_ID"; then
    xcrun simctl install "$DEVICE_ID" "$app" 1>&2
  elif xcrun devicectl --version >/dev/null 2>&1; then
    xcrun devicectl device install app --device "$DEVICE_ID" "$app" 1>&2
  elif command -v ios-deploy >/dev/null 2>&1; then
    ios-deploy --id "$DEVICE_ID" --bundle "$app" --no-wifi 1>&2
  else
    echo "error: need Xcode 15+ (devicectl) or ios-deploy for physical devices" >&2
    exit 1
  fi
}

install_android_artifact() {
  local apk="$1"
  if [[ -z "$apk" || ! -f "$apk" ]]; then
    echo "error: no APK to install (build may have been skipped — re-run without install-only)" >&2
    exit 1
  fi
  adb -s "$DEVICE_ID" install -r "$apk" 1>&2
}

# Generate the native project for $1 (ios|android) when it is missing or was
# generated from different inputs. Plain `prebuild`, never `--clean`: a
# downstream project may have hand-edited its native directory, and silently
# discarding that would be worse than the staleness this is fixing. If the
# regenerated project needs a clean slate, delete the directory.
#
# Expo itself still clears a native directory it finds malformed (an ios/ with
# no Xcode project, an android/ without its Gradle files), and logs
# "Clearing ios" when it does: without a terminal it doesn't ask.
ensure_prebuild() {
  local platform="$1"
  local want
  want=$(prebuild_hash) || return 1
  if [[ ! -d "$platform" ]] || golem_stale "prebuild-$platform" "$want"; then
    echo "expo prebuild ($platform)..." >&2
    $PM_RUNNER prebuild --platform "$platform" 1>&2 || return 1
    # Re-hash after, for the same reason: prebuild may touch the config it
    # was generated from.
    local got
    got=$(prebuild_hash) || return 1
    golem_stamp "prebuild-$platform" "$got"
  fi
}

# The command that prints the runtime version this code resolves to, as
# expo-updates computes it, among other output.
RESOLVE_RUNTIME_VERSION=("${PM_RUNNER% expo}" expo-updates runtimeversion:resolve --platform "$PLATFORM")

# The runtime version, from that command's output on stdin.
parse_runtime_version() {
  node -e '
      let t = "";
      process.stdin.on("data", d => (t += d)).on("end", () => {
        const line = t.trim().split("\n").pop() || "{}";
        const rv = JSON.parse(line).runtimeVersion;
        if (!rv) process.exit(1);
        console.log(rv);
      });'
}

resolve_runtime_version() {
  "${RESOLVE_RUNTIME_VERSION[@]}" 2>/dev/null | parse_runtime_version
}

# For a local build that golem serves updates to, the runtime version is
# resolved once and given to both the build and the export. A fingerprint
# taken during the native build differs from one taken after it: Gradle
# writes into node_modules/expo-updates/expo-updates-gradle-plugin, which
# the fingerprint hashes.
pin_runtime_version() {
  [[ -n "${GOLEM_UPDATES_DIR:-}" ]] || return 0
  PINNED_RUNTIME_VERSION=$(resolve_runtime_version) || {
    echo "error: could not resolve the runtime version (is expo-updates installed?)" >&2
    return 1
  }
  export EXPO_UPDATES_FINGERPRINT_OVERRIDE="$PINNED_RUNTIME_VERSION"
}
PINNED_RUNTIME_VERSION=""

# The pre_build hook prepares the sources (codegen, say) for the build, and
# for the export too: it runs once, before whichever comes first.
PRE_BUILD_RAN=0
run_pre_build() {
  [[ "$PRE_BUILD_RAN" == "1" ]] && return 0
  PRE_BUILD_RAN=1
  if [[ "$MODE" != "install-only" ]]; then
    golem_hook pre_build
  fi
}

# The runtime version a local build was made with, kept next to its
# artifact so that it goes when the artifact does.
STAMP_FILE=".golem-runtime-version"

# Whether the build in `dir` can be reused: LOCAL_MATCH=fingerprint, not
# --rebuild, and built with the runtime version this code resolves to.
local_build_matches() {
  local dir="$1"
  [[ "$LOCAL_MATCH" == "fingerprint" && "$GOLEM_REBUILD" != "1" ]] || return 1
  [[ -n "$PINNED_RUNTIME_VERSION" && -f "$dir/$STAMP_FILE" ]] || return 1
  [[ "$(cat "$dir/$STAMP_FILE")" == "$PINNED_RUNTIME_VERSION" ]] || return 1
  if ! runtime_version_is_fingerprint; then
    echo "LOCAL_MATCH=fingerprint: building, since the app config's runtimeVersion policy is not \"fingerprint\"" >&2
    return 1
  fi
}

# Whether the app config computes the runtime version from the native
# fingerprint. Under another policy (appVersion, say) it stays the same
# across native changes, and a kept build would miss them.
runtime_version_is_fingerprint() {
  $PM_RUNNER config --type public --json 2>/dev/null | node -e '
    let t = "";
    process.stdin.on("data", d => (t += d)).on("end", () => {
      const c = JSON.parse(t);
      const rv = (c[process.argv[1]] || {}).runtimeVersion ?? c.runtimeVersion;
      process.exit(rv && rv.policy === "fingerprint" ? 0 : 1);
    });' "$PLATFORM"
}

# Before a build: a build that fails partway leaves the stamp of the one it
# overwrote.
unstamp_local_build() {
  rm -f "$1/$STAMP_FILE"
}

stamp_local_build() {
  local dir="$1"
  [[ -n "$PINNED_RUNTIME_VERSION" && -d "$dir" ]] || return 0
  echo "$PINNED_RUNTIME_VERSION" > "$dir/$STAMP_FILE"
}

# ── local build ─────────────────────────────────────────────────────
build_local() {
  case "$PLATFORM" in
    ios)
      local products
      if golem_is_simulator "$DEVICE_ID"; then
        products="$DERIVED_DATA/Build/Products/$CONFIGURATION-iphonesimulator"
      else
        products="$DERIVED_DATA/Build/Products/$CONFIGURATION-iphoneos"
      fi
      if [[ "$MODE" != "install-only" ]]; then
        golem_ensure_deps "$PM_INSTALL"
        run_pre_build
        ensure_prebuild ios
        pin_runtime_version || exit 1
      fi
      if [[ "$MODE" == "install-only" ]]; then
        echo "install-only: reusing prior iOS build for $DEVICE_ID" >&2
      elif local_build_matches "$products" && [[ -n "$(golem_pick_app "$products")" ]]; then
        echo "reusing the local iOS build: runtime version $PINNED_RUNTIME_VERSION is unchanged" >&2
      else
        local proj
        local ws
        ws=$(find ios -maxdepth 1 -name "*.xcworkspace" -print -quit 2>/dev/null || true)
        if [[ -n "$ws" ]]; then
          proj=(-workspace "$ws")
        else
          proj=(-project "$(find ios -maxdepth 1 -name '*.xcodeproj' -print -quit)")
        fi
        # Expo derives the scheme from the app name (unpredictable munging), so
        # if IOS_SCHEME is empty, discover it. List schemes from the app's
        # .xcodeproj — NOT the workspace, whose schemes are dominated by
        # CocoaPods (building one of those succeeds but produces no app .app).
        local scheme="$IOS_SCHEME"
        if [[ -z "$scheme" ]]; then
          local appproj
          appproj=$(find ios -maxdepth 1 -name '*.xcodeproj' -print -quit)
          scheme=$(xcodebuild -list -project "$appproj" 2>/dev/null \
            | awk '/Schemes:/{f=1; next} f && NF {print $1; exit}')
        fi
        if [[ -z "$scheme" ]]; then
          echo "error: could not determine an iOS scheme; set IOS_SCHEME in the script" >&2
          exit 1
        fi
        local dest
        if golem_is_simulator "$DEVICE_ID"; then
          dest="platform=iOS Simulator,id=$DEVICE_ID"
        else
          dest="platform=iOS,id=$DEVICE_ID"
        fi
        echo "building $scheme ($CONFIGURATION) for $DEVICE_ID..." >&2
        unstamp_local_build "$products"
        xcodebuild "${proj[@]}" \
          -scheme "$scheme" \
          -configuration "$CONFIGURATION" \
          -destination "$dest" \
          -derivedDataPath "$DERIVED_DATA" \
          build 1>&2
        stamp_local_build "$products"
      fi
      install_ios_artifact "$(golem_pick_app "$products")"
      ;;
    android)
      local apks="android/app/build/outputs/apk/$GRADLE_VARIANT"
      if [[ "$MODE" != "install-only" ]]; then
        golem_ensure_deps "$PM_INSTALL"
        run_pre_build
        ensure_prebuild android
        pin_runtime_version || exit 1
      fi
      if [[ "$MODE" == "install-only" ]]; then
        echo "install-only: reusing prior APK for $DEVICE_ID" >&2
      elif local_build_matches "$apks" && [[ -n "$(golem_pick_apk "$apks")" ]]; then
        echo "reusing the local Android build: runtime version $PINNED_RUNTIME_VERSION is unchanged" >&2
      else
        echo "building Android ($GRADLE_VARIANT)..." >&2
        local tasks=(":app:assemble$CONFIGURATION")
        # Gradle counts expo-updates' runtime version task as up to date
        # when only its inputs outside Gradle changed (the pinned value
        # among them), and the APK would keep a stale runtime version.
        if [[ -n "${GOLEM_UPDATES_DIR:-}" ]]; then
          tasks=(":app:create${CONFIGURATION}UpdatesResources" --rerun "${tasks[@]}")
        fi
        unstamp_local_build "$apks"
        ( cd android && ./gradlew "${tasks[@]}" ) 1>&2
        stamp_local_build "$apks"
      fi
      install_android_artifact "$(golem_pick_apk "$apks")"
      ;;
    *)
      echo "error: unknown platform $PLATFORM" >&2
      exit 1
      ;;
  esac
}

# ── EAS cloud build ─────────────────────────────────────────────────
# The first build in a JSON list from `eas build:list` or `eas build` that
# suits the target device and has an app to download: prints its URL. An iOS
# simulator runs only a simulator build (ios.simulator: true in the profile),
# and a phone only a device build.
eas_pick_artifact() {
  node -e '
    let text = "";
    process.stdin.on("data", d => (text += d)).on("end", () => {
      const parsed = JSON.parse(text || "[]");
      const wantSim = process.argv[1] === "ios-sim" ? true : process.argv[1] === "ios-device" ? false : null;
      const build = [].concat(parsed).find(b =>
        b && b.artifacts && b.artifacts.applicationArchiveUrl &&
        (wantSim === null || b.isForIosSimulator === wantSim));
      if (build) console.log(build.artifacts.applicationArchiveUrl);
    });' "$1"
}

# What the code under test is, as EAS_MATCH asks: the `eas build:list` flags
# that find a build of it.
eas_match_flags() {
  case "$EAS_MATCH" in
    fingerprint)
      golem_ensure_deps "$PM_INSTALL" || return 1
      local hash
      hash=$(eas fingerprint:generate --platform "$PLATFORM" --build-profile "$EAS_PROFILE" \
        --json --non-interactive \
        | node -e 'let t="";process.stdin.on("data",d=>t+=d).on("end",()=>console.log(JSON.parse(t).hash||""))') || return 1
      if [[ -z "$hash" ]]; then
        echo "error: eas fingerprint:generate gave no hash" >&2
        return 1
      fi
      echo "eas: fingerprint $hash" >&2
      echo "--fingerprint-hash $hash"
      ;;
    commit)
      local sha
      sha=$(git rev-parse HEAD) || return 1
      if [[ -n "$(git status --porcelain 2>/dev/null)" ]]; then
        echo "warning: the working tree has uncommitted changes, which a build of commit $sha does not have" >&2
      fi
      echo "eas: commit $sha" >&2
      echo "--git-commit-hash $sha"
      ;;
    latest) echo "" ;;
    *)
      echo "error: unknown EAS_MATCH='$EAS_MATCH' (expected fingerprint, commit or latest)" >&2
      return 1
      ;;
  esac
}

build_eas() {
  if ! command -v eas >/dev/null 2>&1; then
    echo "error: eas-cli not found — install it (npm i -g eas-cli) for EXPO_BUILD_MODE=eas" >&2
    exit 1
  fi
  if [[ -z "${EXPO_TOKEN:-}" ]] && ! eas whoami >/dev/null 2>&1; then
    echo "error: EXPO_BUILD_MODE=eas needs EXPO_TOKEN, or \`eas login\` on this machine" >&2
    exit 1
  fi

  local target="$PLATFORM"
  if [[ "$PLATFORM" == "ios" ]]; then
    if golem_is_simulator "$DEVICE_ID"; then target=ios-sim; else target=ios-device; fi
  fi
  local list_flags=()
  [[ "$target" == "ios-sim" ]] && list_flags=(--simulator)
  local artifact_url=""

  if [[ "$MODE" != "install-only" ]]; then
    if [[ "$GOLEM_REBUILD" != "1" ]]; then
      local match
      match=$(eas_match_flags) || exit 1
      echo "eas: looking for a finished $PLATFORM build on profile '$EAS_PROFILE' (EAS_MATCH=$EAS_MATCH)..." >&2
      # shellcheck disable=SC2086 # $match is empty or a flag and its value
      artifact_url=$(eas build:list --platform "$PLATFORM" --build-profile "$EAS_PROFILE" \
        --status finished ${list_flags[@]+"${list_flags[@]}"} $match --limit 10 \
        --json --non-interactive | eas_pick_artifact "$target") || exit 1
    fi
    if [[ -n "$artifact_url" ]]; then
      echo "eas: reusing a matching build" >&2
    else
      echo "eas: no matching build (or --rebuild) — starting a cloud build..." >&2
      artifact_url=$(eas build --platform "$PLATFORM" --profile "$EAS_PROFILE" \
        --non-interactive --wait --json | eas_pick_artifact "$target") || exit 1
      if [[ -z "$artifact_url" ]]; then
        if [[ "$target" == "ios-sim" ]]; then
          echo "error: the EAS build has no simulator app; set \"ios\": { \"simulator\": true } in profile '$EAS_PROFILE' of eas.json" >&2
        else
          echo "error: the EAS build produced no downloadable app for this device" >&2
        fi
        exit 1
      fi
    fi
    mkdir -p build/eas
    echo "eas: downloading $artifact_url" >&2
    curl -fSL "$artifact_url" -o "build/eas/app-$PLATFORM.bin" 1>&2
  else
    echo "install-only: reusing prior EAS artifact for $DEVICE_ID" >&2
  fi

  case "$PLATFORM" in
    ios)
      # A simulator build is a .tar.gz of the .app; a device build is an .ipa.
      if [[ "$target" == "ios-sim" ]]; then
        rm -rf build/eas/ios-extract && mkdir -p build/eas/ios-extract
        tar -xzf build/eas/app-ios.bin -C build/eas/ios-extract
        install_ios_artifact "$(golem_pick_app build/eas/ios-extract 3)"
      else
        cp -f build/eas/app-ios.bin build/eas/app-ios.ipa
        install_ios_artifact build/eas/app-ios.ipa
      fi
      ;;
    android)
      cp -f build/eas/app-android.bin build/eas/app-android.apk
      install_android_artifact build/eas/app-android.apk
      ;;
    *)
      echo "error: unknown platform $PLATFORM" >&2
      exit 1
      ;;
  esac
}

# ── update export ───────────────────────────────────────────────────
# The environment the build had, for an export: Metro inlines EXPO_PUBLIC_*
# values, and the config computes the runtime version from it. A local build
# had this shell's; an EAS build had its profile's `env` in eas.json, and the
# EAS environment variables when the profile names an `environment`.
export_env() {
  if [[ "$BUILD_MODE" != "eas" ]]; then
    "$@"
    return
  fi
  # The profile's `environment` (maybe empty), then its `env`, one KEY=VALUE
  # per line.
  local profile environment
  profile=$(node -e '
    const fs = require("fs");
    let p = {};
    try {
      p = (JSON.parse(fs.readFileSync("eas.json", "utf8")).build || {})[process.argv[1]] || {};
    } catch (e) {}
    console.log(p.environment || "");
    for (const [k, v] of Object.entries(p.env || {})) console.log(`${k}=${v}`);
  ' "$EAS_PROFILE") || return 1
  environment=$(head -n 1 <<< "$profile")
  local assignments
  assignments=$(tail -n +2 <<< "$profile")
  local env_args=(EAS_BUILD_PROFILE="$EAS_PROFILE")
  local line
  while IFS= read -r line; do
    [[ -n "$line" ]] && env_args+=("$line")
  done <<< "$assignments"
  if [[ -n "$environment" ]]; then
    env "${env_args[@]}" eas env:exec "$environment" "$(printf '%q ' "$@")" --non-interactive
  else
    env "${env_args[@]}" "$@"
  fi
}

# Export the checkout's JS into $GOLEM_UPDATES_DIR/<platform>, beside the
# runtime version it was made for and the public config. Written to a new
# folder and swapped in, so a run on another device never reads half of it.
export_update() {
  local out="$GOLEM_UPDATES_DIR/$PLATFORM"
  local next="$out.next"
  rm -rf "$next"
  mkdir -p "$GOLEM_UPDATES_DIR"
  # Metro's transform cache does not key on EXPO_PUBLIC_ values, which the
  # bundle inlines: a cached transform keeps the old value. Clear it when they
  # change.
  local public_env
  public_env=$(export_env env 2>/dev/null | { grep '^EXPO_PUBLIC_' || true; } | sort | shasum | cut -d' ' -f1) || public_env=""
  local clear=()
  if golem_stale "export-public-env-$PLATFORM" "$public_env"; then
    clear=(--clear)
  fi
  echo "expo export ($PLATFORM) for golem's update server..." >&2
  export_env $PM_RUNNER export --platform "$PLATFORM" ${clear[@]+"${clear[@]}"} --output-dir "$next" 1>&2 || return 1
  local rv="$PINNED_RUNTIME_VERSION"
  if [[ -z "$rv" ]]; then
    rv=$(export_env "${RESOLVE_RUNTIME_VERSION[@]}" 2>/dev/null | parse_runtime_version) || {
      echo "error: could not resolve the runtime version (is expo-updates installed?)" >&2
      return 1
    }
  fi
  echo "$rv" > "$next/runtimeVersion"
  export_env $PM_RUNNER config --type public --json > "$next/expoConfig.json" || return 1
  if ! node -e 'JSON.parse(require("fs").readFileSync(process.argv[1], "utf8"))' "$next/expoConfig.json" 2>/dev/null; then
    echo "error: expo config printed more than its JSON, so golem cannot serve this export: $next/expoConfig.json" >&2
    return 1
  fi
  rm -rf "$out.old"
  if [[ -d "$out" ]]; then mv "$out" "$out.old"; fi
  mv "$next" "$out"
  rm -rf "$out.old"
  golem_stamp "export-public-env-$PLATFORM" "$public_env"
}

case "$BUILD_MODE" in
  local) build_local ;;
  eas)   build_eas ;;
  *)
    echo "error: unknown EXPO_BUILD_MODE='$BUILD_MODE' (expected 'local' or 'eas')" >&2
    exit 1
    ;;
esac

# install-only reuses the build the first device made, and that pass exported.
if [[ -n "${GOLEM_UPDATES_DIR:-}" && "$MODE" != "install-only" ]]; then
  golem_ensure_deps "$PM_INSTALL"
  run_pre_build
  export_update
fi

golem_hook post_install

echo "installed $BUNDLE_ID on $DEVICE_ID" >&2
