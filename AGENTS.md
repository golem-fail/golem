# golem — agent workflow

CLI: `README.md` · versions: `docs/versioning.md` · tracking: [GitHub Issues](https://github.com/golem-fail/golem/issues) (preferred) + `docs/roadmap.md` (being migrated — see [Tracking](#tracking-issues-vs-roadmap)).

## Tracking (issues vs roadmap)
Prefer **GitHub Issues** for any work with a clear problem, reproduction, and acceptance criteria — set the issue **Type** (Bug/Feature/Task), scoped **labels** (`platform:`/`host:`/`lang:`/`framework:`/`area:`/`action:`), **Effort**, and **blocked by** where relevant. `docs/roadmap.md` is a **temporary** home for still-vague items (no crisp repro/acceptance); we're gradually migrating them to issues and roadmap.md will eventually be deleted. Rule of thumb: if you can write Problem + Reproduction + Acceptance, file an issue, not a roadmap entry.

## Gate before every commit (after coding)
- Unit: `cargo t` (nextest; NOT `cargo test --release`). Output shows only fail/retry/slow by default (no tailing needed); `--status-level pass` for full output.
- iOS companion Swift logic changed (`companions/ios`): `./scripts/test-ios-companion.sh` (Swift Testing on a sim; `cargo t` does NOT cover Swift — not part of nextest).
- Lint: `cargo clippy --workspace --all-targets -- -D warnings` (CI fails on any warning; the workspace also denies `unwrap_used`, and `print!`/`println!`/`stdout()` outside the command renderers — stdout carries command output and `golem mcp`'s JSON-RPC; see `clippy.toml`). A child process golem spawns gets a piped or null stdout, never an inherited one.
- Format: `cargo fmt --all -- --check` (uses the pinned toolchain; matches CI). Opt-in pre-push hook: `git config core.hooksPath .githooks` (also runs the private-data check below).
- Private data: `scripts/check-public-data.sh range origin/main HEAD`. Every domain in added lines and commit messages must be on `.github/allowed-domains.txt`, and author, committer and sign-off addresses must be GitHub no-reply ones. CI runs it on each PR, but a pushed branch is already public, so run it (or the hook) before pushing.
- Docs: `docs/{actions-reference,selectors,test-structure,fake-data,error-codes,app-install}.md` are generated. Edit the parts in `docs/src/`, then `GOLEM_UPDATE_DOCS=1 cargo nextest run -p golem-docs` (see `docs/contributing.md`). `docs/mcp-context.md` too: after an MCP tool, description or instructions change, `GOLEM_UPDATE_DOCS=1 cargo nextest run -p golem-cli mcp_context`.
- E2E per matrix, live on sim/emu.
- New features SHALL add/amend Rust tests. Goal = full unit + e2e coverage.
- New test >2s = nextest SLOW: justify, or find faster test with same coverage.
- Sign off every commit: `git commit -s` (the DCO check fails unsigned commits — see `docs/contributing.md`). Author identity is the repo-local GitHub no-reply (auto); do NOT override it or reintroduce a personal/work email.
- PR body needs a release-notes block — a `## Release notes` header, then one or more `- category: line` bullets (`- fixed:`/`- added:`/`- internal:`/…) between the `<!-- release-notes -->` and `<!-- /release-notes -->` markers — the leading `- ` is required, and note the slash in the closing marker (the header is required and CI checks for it — any heading text passes; the generator reads the markers, the header orients a human reviewer) — or the `no-release-note` label, else the required gate blocks merge.
- Stacked PRs (a PR that builds on another open PR): use GitHub stacked PRs through the `gh stack` extension (`gh extension install github/gh-stack`). Do not chain base branches by hand. Start a new stack with `gh stack init`, add layers with `gh stack add`, and push and open the PRs with `gh stack submit`. To make PRs that are already open into a stack, run `gh stack link --base main <pr>…`, bottom to top. Merge from the bottom up. Merging the top PR merges the whole stack.

## Keep private work out of the public repo
golem is tested against private apps; their details never go into this repo or its issues, PRs and commits. That covers app and company names, bundle ids, domains (staging ones too), repo paths, email addresses and on-screen text. Write findings with reserved names instead: `com.example.app`, `staging.example.com`, `user@example.com`, `apps/mobile`, "ClientApp". A real domain is not a placeholder either: an address or bundle id at a registrable domain belongs to someone. `scripts/check-public-data.sh` catches domains and addresses, not names, so the names are on you.

## Where information belongs (How / What / Why / Why not)
Put each fact where it lives; don't write it in the wrong place.
- **Code = How** — mechanics. Code already states how; don't paraphrase it in comments (skip obvious what/how narration).
- **Tests = What** — spec + expected behavior, via test names + assertions.
- **Commit logs = Why** — why the change was made (background, context, intent). Rationale like "because it became X", "replaced Y", "previously it was Z" goes here, NOT in code comments (rots into a lie after later edits).
- **Code comments = Why not** — why an alternative was rejected, non-obvious constraints, pitfalls avoided. Limit comments to "deliberately did it this way" reasons the code alone can't convey.

Before adding a comment ask: "is this *why not*, or just *why* (excuse for a change)?" — if the latter, don't write it. Match surrounding comment density + style; don't annotate self-explanatory code when neighbors have none.

## Matrix — by change type
| Change | unit+clippy | e2e | bump |
|---|---|---|---|
| Docs / non-code only | skip (`docs/src`: `cargo nextest run -p golem-docs`) | skip | — |
| Rust tests only (no non-test code touched) | ✓ | skip | — |
| `*.test.toml` only | skip | that flow, both platforms | — |
| Test app (`test-app`/`test-app-b`/`test-app-e`) | only if app has own tests (none yet) | ✓ | — |
| Rendering only (`golem-report`, not run logic) | ✓ | any 1 platform | — |
| Core / functional (runner, driver, element, cli…) | ✓ | 1 android + 1 ios | — |
| One companion only | ✓ | that 1 platform | ✓ |
| Both companions / companion+core | ✓ | both | ✓ |

Any non-test code change (even a fn → `pub`) = its real category, not "tests only".
Prefer e2e relevant to the change; else any generic flow (`e2e/tap.test.toml`).

## Core invariant: visible tree judges, full tree only hints
golem tests like a human — target/assert ONLY against the visible (filtered) tree (`filter_viewport` on `effective_bounds`/`visible_bounds`, ancestor-clip-aware via IntersectionObserver in webviews). The full (unfiltered) tree is for hints that speed/steer but never decide pass/fail: auto-scroll direction, overshoot reversal, settle fingerprints. Reading the full tree to judge a step succeeded = bug (passes on what the user can't see). See [Visibility model](docs/architecture.md#visibility-model--the-visible-tree-decides-coverage-the-full-tree-only-hints).

## Run e2e
```
# fast (no companion change): reuses installed app+companion
cargo run -- run e2e/<flow>.test.toml --no-build --platform android|ios
# companion changed: bump first (invalidates cache), then full build/install
./scripts/bump-version.sh --patch
cargo run -- run e2e/<flow>.test.toml --platform android|ios
```
Versions never go backwards; final commit may skip numbers.

Own daemon for a dev build: `export GOLEM_SOCKET=$PWD/.golem/d.sock`. golem normally shares one daemon per user, on `~/.golem/golem.sock`; this gives the dev build its own. Use it whenever another golem may run on this machine: another worktree, or an install from Homebrew or npm. On a shared socket, a different build of the same version drains the running daemon and waits for its runs, and an older version fails while a newer daemon is up. Two daemons don't coordinate devices, so give each its own device or platform.

## E2E failure
Spawn subagent → report cause/summary → check [GitHub Issues](https://github.com/golem-fail/golem/issues) + `docs/roadmap.md` (known?).
Regression = fix before commit unless user says track it. When done, close the issue (or delete the roadmap entry).
