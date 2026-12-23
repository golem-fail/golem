# Contributing

← [Back to README](../README.md) · See also [Architecture](architecture.md) · [Companions](companions.md) · [Versioning](versioning.md)

golem is a Cargo workspace. The agent-facing workflow lives in [`AGENTS.md`](../AGENTS.md); this doc is the human-readable version of the same gates and matrix.

## Gate before every commit

Run these after coding, before committing:

- **Format:** `cargo fmt --all -- --check`. Uses the toolchain pinned in `rust-toolchain.toml`, so it matches CI exactly. See [Git hooks](#git-hooks-optional) for an opt-in pre-push check.
- **Unit tests:** `cargo t` (nextest, debug). **Not** `cargo test --release` — nextest debug is far faster. Output shows only fail/retry/slow by default; add `--status-level pass` for full output.
- **Lint:** `cargo clippy --workspace --all-targets -- -D warnings`. CI fails on any warning. The workspace also denies `unwrap_used` — no `.unwrap()` in non-test code.
- **iOS companion Swift changes** (`companions/ios`): `./scripts/test-ios-companion.sh` (Swift Testing on a simulator). `cargo t` does **not** cover Swift.
- **E2E** per the matrix below, run live on a simulator/emulator.

New features SHALL add or amend Rust tests — the goal is full unit + e2e coverage. A new test that takes >2s shows up as a nextest SLOW: justify it, or find a faster test with the same coverage.

## What to run, by change type

| Change | unit + clippy | e2e | version bump |
|---|---|---|---|
| Docs / non-code only | skip (except `docs/src`, below) | skip | — |
| Rust tests only (no non-test code touched) | ✓ | skip | — |
| `*.test.toml` only | skip | that flow, both platforms | — |
| Test app (`test-app` / `test-app-b` / `test-app-e`) | only if app has own tests | ✓ | — |
| Rendering only (`golem-report`, not run logic) | ✓ | any 1 platform | — |
| Core / functional (runner, driver, element, cli…) | ✓ | 1 android + 1 ios | — |
| One companion only | ✓ | that 1 platform | ✓ |
| Both companions / companion + core | ✓ | both | ✓ |

Any non-test code change — even making a `fn` `pub` — counts as its real category, not "tests only". Prefer an e2e flow relevant to the change; otherwise run a generic flow such as `e2e/tap.test.toml`.

## Docs built from parts

The website (golem.fail) shows most of `docs/` as of the latest release. Its own text and clips are in [`website/`](../website/README.md).

Six pages are built from parts in [`docs/src`](src): `actions-reference`, `selectors`, `test-structure`, `fake-data`, `error-codes` and `app-install`. Do not edit `docs/<page>.md` itself. Edit the part in `docs/src/<page>/`, then write the page:

```bash
GOLEM_UPDATE_DOCS=1 cargo nextest run -p golem-docs
```

- A part is one section: `<order>-<name>.md`. The number sets the order; `00-intro.md` comes first in its folder.
- The page's table of contents is generated at `<!-- toc -->` (`<!-- toc depth=2 -->` for `##` only).
- The path without the numbers is the part's address for the MCP help, for example `actions-reference/interaction/tap`.
- A `<name>.llm.md` next to a part replaces that part for the MCP help only. Add one only when the human text is right for humans but too long for an LLM.
- A `<!-- summary: … -->` line under a part's heading is the part's line in a `help` list. Write one when the heading says no more than the part's name. Put it in the file that `help` serves: the `.llm.md` file, if the part has one. A test lists each part that needs one.
- A `<!-- collapsed -->` line in a group's file makes its parent's `help` list give the group's summary and how to open it, not the names of its items. Use it for a group that few flows need, or whose own text each of its items depends on. In `act`, `help("act")` lists the actions of every other group, so an agent skips the group's own text: a test requires that a group with more than a sentence of its own text be collapsed.

`cargo t` fails when a page differs from its parts, or when a link or anchor in a page does not resolve.

[`docs/mcp-context.md`](mcp-context.md) is generated too: everything an MCP client receives from `golem mcp` (the instructions, the tool list, and each `help` answer). After a change to a tool, its description, the instructions or a docs part, write it with `GOLEM_UPDATE_DOCS=1 cargo nextest run -p golem-cli mcp_context`.

## Git hooks (optional)

The repo ships a pre-push hook in [`.githooks/`](../.githooks) that runs `cargo fmt --all -- --check` before a push — the one gate that silently diverges between a local edit and CI. It's fmt-only on purpose: instant and deterministic, where a hook that compiled the workspace would make every push slow. Heavier gates (clippy, tests, e2e) stay in CI and the commit gate above.

Git never auto-installs repo-tracked hooks, so opt in once per clone:

```bash
git config core.hooksPath .githooks
```

Bypass a single push with `git push --no-verify`. CI remains the real gate either way — the hook just catches formatting locally so it never round-trips through a failed CI run.

## Running e2e

```bash
# Fast (no companion change): reuses the installed app + companion
cargo run -- run e2e/<flow>.test.toml --no-build --platform android|ios

# Companion changed: bump first (invalidates the install cache), then full build/install
./scripts/bump-version.sh --patch
cargo run -- run e2e/<flow>.test.toml --platform android|ios
```

Versions only ever go forward — a final commit may skip numbers. See [Versioning](versioning.md) for which files carry a version and why a companion change requires a bump (it invalidates the install cache so the new companion actually ships to the device).

### The MCP server

`golem-cli/tests/mcp_live.rs` drives the real `golem mcp` binary with a scripted MCP client against `test-app`. The tests are ignored by default, because they need a booted device with the test app and its companion installed. Run one platform at a time:

```bash
GOLEM_E2E_PLATFORM=android cargo nextest run -p golem-cli --test mcp_live --run-ignored only
GOLEM_E2E_PLATFORM=ios GOLEM_E2E_DEVICE=<udid> cargo nextest run -p golem-cli --test mcp_live --run-ignored only
```

`GOLEM_E2E_DEVICE` picks the device when more than one is booted. The tests cover these scenarios:

- Write a flow, export it, then pass it with `golem run`.
- Add a step to an e2e flow, and keep its comments and format.
- Open an e2e flow without running it, edit a step, and pass the flow again with `draft_run`.
- Read the launch line and a crash with `app_logs`.
- Get `pending`, `busy`, `wait` and `status` with `--soft-timeout 5`.
- Kill the MCP client while `golem run` runs on the other platform. The run passes, and the device is free. This test needs a booted device of each platform.

Run them when you change `golem mcp`, the session code in `golem-orchestrator`, or the daemon.

## When an e2e fails

Investigate one thing at a time. Identify the cause, summarise it, and check whether it's a known issue. A regression must be fixed before commit unless it's explicitly deferred. Don't add test workarounds that hide an engine bug — fix the engine.

## Tracking work — issues vs roadmap

Prefer **[GitHub Issues](https://github.com/golem-fail/golem/issues)** for any work with a clear problem, reproduction, and acceptance criteria. Set the issue **Type** (Bug / Feature / Task), scoped **labels** (`platform:`, `host:`, `lang:`, `framework:`, `area:`, `action:`), **Effort**, and mark **blocked by** where a dependency exists.

[`docs/roadmap.md`](roadmap.md) is a **temporary** holding pen for still-vague ideas that don't yet have a crisp reproduction or acceptance criteria. We're gradually migrating those into issues, and the file will eventually be deleted. Rule of thumb: **if you can write Problem + Reproduction + Acceptance, open an issue — not a roadmap entry.**

## Where things live

See [Architecture](architecture.md) for the crate map and the end-to-end execution model, and [Companions](companions.md) for the on-device iOS/Android harnesses.

## Release notes

Release notes are generated from PRs by [`scripts/release-notes.sh`](../scripts/release-notes.sh) (run by `release.sh` at release time), so each PR describes its own changes in a marked block in the description — one `- ` bullet per change, each prefixed with a category. The bullet is required (the [sync action](../.github/workflows/release-note-sync.yml) only recognises bulleted lines, so a bare entry would be duplicated rather than deduped against). A heading above the markers is **required** (it's in the [PR template](../.github/pull_request_template.md)), and [the gate](../.github/workflows/release-note-check.yml) enforces it. The generator keys off the `<!-- release-notes -->` markers, which are HTML comments — so without a heading the notes render to a reviewer as bullets appearing from nowhere mid-description. Any heading text passes: the check confirms a separator exists, not that it is well written.

```text
## Release notes
<!-- release-notes -->
- added: swipe_until scrolls until a target is visible
- fixed: scroll overshoot no longer reverses on RTL
- breaking: --platform is now required when both companions are embedded
- security: bumped rustls to patch RUSTSEC-2026-xxxx
- internal: release notes are now generated from PR blocks
<!-- /release-notes -->
```

Categories (test-writer audience first): **`breaking`**, **`added`**, **`improved`**, **`fixed`**, **`security`**, **`deprecated`** are shown; **`internal`** (contributor-facing — tooling, refactors, CI, tests) renders collapsed, like dependencies. Synonyms are accepted (`feat`=added, `fix`=fixed, `changed`/`perf`=improved, `dev`/`chore`=internal). A PR may list several lines and mix categories.

You can also write the note as a `Release-Note:` git trailer in a commit; a [sync action](../.github/workflows/release-note-sync.yml) lifts it into the PR block. The [PR template](../.github/pull_request_template.md) pre-fills the block, and a [Release note check](../.github/workflows/release-note-check.yml) fails any PR that omits it — unless labelled `no-release-note` (pure ci/docs) or opened by a bot. Dependency bumps need **no** line: the notes compute those from the lockfile diff (direct deps only; transitive churn collapses to a count).

## Developer Certificate of Origin

golem is dual-licensed under your choice of AGPL-3.0-only or FSL-1.1-ALv2 (see [LICENSE](../LICENSE)). By contributing, you license your contribution under both, so every recipient can choose either licence for it, as they can for the rest of golem; under the FSL, it becomes available under Apache-2.0 along with the version it ships in. Changes to the device companions in `companions/` are contributed under Apache-2.0, and changes to the templates and examples that [LICENSE](../LICENSE) lists as MIT-0 are contributed under MIT-0, matching the licence of the files you change. There is no CLA and no copyright assignment: you keep the copyright in your contribution. Contributions are accepted under the [Developer Certificate of Origin](https://developercertificate.org/), a lightweight sign-off.

Sign off every commit with `git commit -s`, which appends a line taken from your git identity:

```text
Signed-off-by: Your Name <you@example.com>
```

By signing off you certify the DCO 1.1: that you wrote the contribution or have the right to submit it under the project's licences, and that you understand it is public and recorded.

**Keeping your email private.** The sign-off needs a stable, attributable identity — not necessarily a personal address. Use GitHub's private no-reply email (`ID+username@users.noreply.github.com`, from GitHub → Settings → Emails → *Keep my email addresses private*) as your `git config user.email`; `-s` will use it and your real address stays out of the history.

**Forgot to sign off?** It's fixable — add it retroactively and force-push your branch:

```bash
git commit --amend --signoff          # the most recent commit
git rebase --signoff origin/main      # every commit since main
```

A [DCO status check](../.github/workflows/dco.yml) runs on every pull request and **fails** if any non-merge commit lacks a `Signed-off-by` matching its author — so a missing sign-off is caught before merge, never silently accepted.

