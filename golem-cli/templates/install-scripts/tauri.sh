#!/usr/bin/env bash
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
TAURI_DIR="{{TAURI_DIR}}"               # path to Tauri project (contains src-tauri/)
IOS_SCHEME="{{IOS_SCHEME}}"             # iOS scheme name
TAURI_CMD="{{TAURI_CMD}}"               # tauri CLI runner (npx/yarn/pnpm/bun/cargo tauri)
PM_INSTALL="{{PM_INSTALL}}"             # dependency install: npm install | yarn | pnpm install | bun install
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

{{>helpers}}

{{>deps}}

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
