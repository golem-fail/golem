# Versioning

← [Back to README](../README.md) · See also [Companions](companions.md) · [Contributing](contributing.md)

All golem components share a single version number.

Prefer the bump script for simplicity:

```bash
./scripts/bump-version.sh --patch   # read current version, bump X.Y.Z -> X.Y.Z+1
./scripts/bump-version.sh 0.5.0      # or set an explicit version
```

It updates all locations listed below and verifies the result. The manual list is kept here for reference.

## Releasing

A release is cut by **pushing a `vX.Y.Z` tag** — the `Release` workflow (`.github/workflows/release.yml`) does everything else. **Do not run `scripts/release.sh` by hand:** the workflow is live (gated on the `RELEASE_ENABLED` repo variable, currently `true`) and invokes `release.sh` itself from the tag; running it locally too would double-publish.

1. **Bump** on a branch — `./scripts/bump-version.sh --patch` (or an explicit `X.Y.Z`) — then open a PR and merge it. The bump edits the companions, so CI runs `android-tests`/`ios-tests` (they're path-gated and skipped on pure-Rust PRs); that's expected and fast (`android-tests` is compile-only). The bump also changes `npm/package.json`, so CI runs `linux-release-build`: the Linux release build in Docker, as the Release workflow runs it (about 12 minutes). If it fails, do not merge: a tag would publish the macOS half of the release before the Linux build fails. The *Release notes preview* workflow comments on the PR with the notes the tag will publish; fix any line in the merged PR it comes from, then rerun the workflow with the bump PR's number to refresh the comment.
2. **Tag the merged commit** and push:

   ```bash
   git tag -a vX.Y.Z <merge-sha> -m "golem vX.Y.Z"
   git push origin vX.Y.Z
   ```

3. The **Release workflow** then, from that tag: builds the macOS binary (both companions embedded), **creates the GitHub Release** + uploads the mac asset + pushes the Homebrew tap formula; builds + uploads the Linux (x86_64 + aarch64) assets; and **publishes `@golem-fail/golem` to npm**: first one version per platform with its binary (`X.Y.Z-linux-x64`, under a dist-tag of the same platform), then `X.Y.Z`, which has them as optional dependencies.

Notes:

- **npm publish is non-idempotent** — a version can't be re-published. If only the npm job failed, rerun it: it skips the platform versions that are already up. If a release is botched, bump to the next patch rather than retrying the same tag.
- **Prereleases don't touch `latest`.** The npm dist-tag follows the git tag: `vX.Y.Z` publishes to `latest`, and anything with a `-` in it (`v0.11.0-rc.1`, or a throwaway `v0.0.0-rc-ci` used to smoke-test the pipeline) publishes to `next`. So an rc is installable with `npm i @golem-fail/golem@next` without changing what a plain `npm i` gives everyone else.
- Release notes are generated automatically (diffed against the previous tag), aggregating the `## Release notes` blocks from the merged PRs.
- Check the workflow is enabled with `gh variable get RELEASE_ENABLED`; `gh variable set RELEASE_ENABLED --body true` enables it, any other value disables it (see the `release.yml` header comment).

## Automatic (workspace-inherited)

Set once in root `Cargo.toml` under `[workspace.package]`:

```toml
[workspace.package]
version = "X.Y.Z"
```

These crates inherit via `version.workspace = true` — no changes needed:

- golem-cli
- golem-runner
- golem-parser
- golem-driver
- golem-element
- golem-devices
- golem-vars
- golem-report
- golem-email

## Manual updates required

### Test app

| File | Field |
|------|-------|
| `test-app/src-tauri/Cargo.toml` | `version` |
| `test-app/package.json` | `version` |
| `test-app/src-tauri/tauri.conf.json` | `version` |

The test app's iOS `Info.plist` is **not** in that list any more. It lives under the generated, fully-ignored `gen/apple/`, and Tauri writes `CFBundleShortVersionString` / `CFBundleVersion` into it from `tauri.conf.json` when it generates the project — so bumping the config is what bumps the bundle.

### Companion apps (health endpoint)

| File | Location |
|------|----------|
| `companions/ios/GolemRunnerUITests/RequestRouter.swift` | `"version"` in `handleHealth()` |
| `companions/android/app/src/androidTest/java/fail/golem/companion/CompanionServer.java` | `"version"` in `/health` handler |

### Companion test assertions

| File | Location |
|------|----------|
| `companions/ios/GolemRunnerUITests/GolemRunnerUITests.swift` | `"version"` in health check test |
| `companions/android/app/src/androidTest/java/fail/golem/companion/CompanionServerTest.java` | `"version"` in health check test |
