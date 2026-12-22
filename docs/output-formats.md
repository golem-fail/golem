# Output Formats

*How the golem reports back.*

← [Back to README](../README.md)

Specify with `--output FORMAT`. Multiple formats can run simultaneously. Result
files are always written to the run's folder, `.golem/results/<run-id>/`, or to
`--output-dir`: `results.json` and `results.toon` always, plus `results.xml`
when `junit` is requested. [`golem results`](cli-reference.md#golem-results)
lists the runs kept, and `golem results --latest` prints the newest one's
folder.

Without `--output`, `golem run` prints `human`, or `toon` when a coding agent
runs it. golem knows an agent by a variable agents set in the shells they run
commands in: `AI_AGENT` or `AGENT` (unless `0`, `false`, `no` or `off`), or
one of `CLAUDE_CODE_CHILD_SESSION`, `CODEX_THREAD_ID`, `CODEX_CI`,
`CODEX_SANDBOX`, `GEMINI_CLI`, `QWEN_CODE`, `COPILOT_AGENT`, `COPILOT_CLI`,
`OPENCODE`, `GOOSE_TERMINAL`, `CURSOR_AGENT`, `PI_CODING_AGENT`, `CRUSH` and
`AGENT_CONTEXT_OUT`. It then says so on stderr:

```text
output: toon (AI_AGENT is set); --output human for the console view
```

A variable that a terminal a person types in can have, such as `CLAUDECODE`,
`TERM_PROGRAM` or `CI`, does not count, so a person always gets `human`. An
agent that sets none of these gets `human` too; pass `--output toon`.

## `human` (default)

Real-time colored output streamed to stderr. Shows step-by-step progress with timing, pass/fail symbols, and a suite summary.

```text
▶ tap.test
  ── tap_interactions ──
  [1][tap_interactions][0] tap on_text="+"
      ✓  [1200ms]
  [2][tap_interactions][1] assert_visible on_text="1" on_below="Counter"
      ✓  [320ms]

  ✓ PASSED  tap.test  [2.1s]
```

Step labels read as `[global_step][block_name][step_within_block]`. With `for_each` iterations, the block name includes the iteration: `[3][login:0][1]`, `[6][login:1][1]`.

With `--verbose`, shows substeps and tree stats. The `{3 trees, 186~190 nodes}` suffix shows how many UI hierarchy fetches the step needed and the node count range across those fetches. Higher tree counts indicate retries or scroll iterations; changing node counts suggest the UI was updating. A substep that takes time ends with how long it took: `element_resolved` how long golem looked before the element showed, `text_input` how long typing took. A step that fails shows what it looked for (`element_not_found`) or what an assertion found instead (`assertion_mismatch`).

Scroll substeps show the strategy number (1-5 per direction), swipe coordinates, and outcome. Strategies vary the swipe distance and position to handle different scroll contexts — strategy 1 is a full-page swipe, higher numbers try shorter or offset swipes to handle inner scrollable containers.
```text
  [3][tap_interactions][2] tap on_text="+"
      ∙ element_resolved "+" bounds=(48,161,43,36) tap=(69,179) 312ms
      ∙ tap (69,179)
      ✓  [2126ms] {3 trees, 186~190 nodes}
  [5][scroll_test][1] read on_right_of="Orientation:" auto_scroll
      ∙ [scroll] ↓ strategy 1 (540,1560)→(540,256) → page scrolled
      ∙ [scroll] ↓ strategy 2 (540,2160)→(540,840) → found at (550,459)
      ∙ element_resolved "Portrait" bounds=(200,459,80,18) tap=(240,468) 6870ms
      ✓  [8234ms] {3 trees, 187~188 nodes}
```

### Skipped steps say why

A step shows as skipped when `if_fail = "ignore"` swallowed its failure. Every
format carries the reason — the code plus the message of the failure that was
ignored — so a skip is readable rather than merely countable:

```text
SKIP [12.001s]  accept_alert timeout=12000  (F408: Step timed out after 12000ms)
```

A step the run never finished (a barrier abort, when another device failed)
also reports as skipped, but carries no reason: the cause is a property of the
flow, not of the step, and is already on the flow's own line.

Steps in a block that never ran at all — excluded by a `where` clause, jumped
over by `--start`, or in an unreached branch target — do not appear in the
report as skipped steps. They emit no events, so there is nothing to annotate.

### Rerun failed flows

When a flow fails, the run ends with one `golem run` command for each failed
flow. The command names the flow file, the device the flow ran on, its seed,
and the run's own `--var`, `--profile`, `--start`, `--a11y`,
`--a11y-min-confidence` and `--dev` flags, so it repeats that flow:

```text
             ── rerun failed ──
               golem run e2e/login.test.toml --os ios:26 --device 'iPhone 17' --seed 1849302817
```

`--var` values are repeated as typed, so a token passed that way shows here
and in `results.json`. A run with no failures prints no block. When the run's
format is not `human`, the command repeats its `--output` too, so the rerun
reads the same.

### Failure evidence

When a step fails, golem saves a screenshot and the UI tree of the failing
screen under the flow's `screenshots/` folder (a browser step saves the tab's
screenshot and a page dump). Every format names both files on the failed step,
so there is no need to run the flow again to see the screen. The human output
prints them under the error:

```text
│                     EF408 Step timed out after 10000ms
╰                     evidence: .golem/results/01kcf3v2h8…/login/iPhone_17/screenshots/5_main_0_4_error.png, .golem/results/01kcf3v2h8…/login/iPhone_17/screenshots/5_main_0_4_error_tree.json
```

The run then ends with the results folder and one `evidence:` line per failed
flow, after the rerun block, so `golem run … | tail` shows them:

```text
             Results: .golem/results/01kcf3v2h8…/  (json, toon)
             evidence: .golem/results/01kcf3v2h8…/login/iPhone_17/screenshots/5_main_0_4_error.png, …_error_tree.json  (login, iPhone 17)
```

With `--no-results` nothing is saved, and no evidence is named. A failed step in
an MCP session names its files too; a session saves them under
`.golem/results/session/<device>/screenshots/`.

## `json`

Structured JSON with suite summary, per-flow results, step details, substeps, and performance snapshots. Printed to stdout (also written to `{output-dir}/results.json`).

A skipped step carries `skip_reason` beside its unchanged `"outcome": "skipped"`; the key is omitted when there is no reason to give.

A flow carries `branches`, one entry per decision of a block with branches, in run order: `{"block", "iteration", "by": "arm"|"else"|"next", "index", "condition", "goto", "waited_ms"}`. `index` (0-based) and `condition` come with `"arm"` only; `waited_ms` counts from the first check. Omitted when no block branched.

A failed flow carries `rerun`: the same command the human output prints for it. Omitted when the flow passed.

A flow that failed for a reason no step carries has `error` with the reason: the flow file did not parse or validate, or an error outside a step stopped the run, such as a failed permission grant before launch. Omitted otherwise.

A failed step carries `screenshot` and `tree`, the files of its [failure evidence](#failure-evidence). Each is omitted when it wasn't saved.

The suite summary carries `install_blocked` alongside `total` / `passed` / `failed` / `skipped`: the subset of `failed` whose app never installed. One broken install fails every flow that references it, so CI can tell a batch of blocked flows from a batch of real regressions.

## `junit`

JUnit XML for CI systems (Jenkins, GitHub Actions, GitLab CI). Each flow maps to a `<testsuite>`, each step to a `<testcase>`. Printed to stdout (also written to `{output-dir}/results.xml`).

A skipped step renders `<skipped message="…"/>` when its reason is known, and a bare `<skipped/>` otherwise.

A flow that failed before any step gets one test case, `flow could not run`, whose message is the reason.

A failed step's test case attaches its [failure evidence](#failure-evidence) in `<system-out>`, one `[[ATTACHMENT|path]]` line per file, which Jenkins and GitLab pick up.

## `toon`

Token-optimized format for LLM analysis. ~40-60% smaller than human format.

```text
S:tap_test d:450 seed:847291036
 +tap:+ 45 t:3/142
 +assert_visible:1 120
R:PASS 2/0/0
```

A skipped step is `-action:target`, gaining the failure code of whatever was ignored when there is one — ` -accept_alert F408`. The code only: TOON is a scan format, and the prose is in the other outputs.

A failed step is `!action:target d:ms code message`, followed by ` shot:path tree:path` for its [failure evidence](#failure-evidence) when it was saved.

A flow that failed for a reason no step carries prints it as ` err message`, before the rerun line. Each further line of a long message, such as a TOML parse error, is indented by two spaces.

A failed flow's [rerun command](#rerun-failed-flows) comes just before its `R:` line, as ` rerun golem run …`.

After a block's steps, ` >target arm:N d:waited condition` (or ` >target else d:…`, ` >target next d:…`) says which block its branch went to and what decided it.

The closing `total:` line reads `total:N×pass,N×fail,N×skip d:duration`, gaining a `,N×blocked` token — a subset of `fail` — when flows failed because their app never installed.

## TOON tree

`golem tree` prints the UI tree in a TOON format by default (`--output toon`). There is one line for each selectable element: an element with text, a label or an id, an element that takes a tap, or a button. Pure layout containers get no line.

```text
tree visible 1344x2992 kb:840 n:34
[1] LinearLayout id=action_bar_root 0,0 1344x2992 @672,1496  ·no_text·tall·
  [2] div label=app 87,48 1170x2943 @672,1519  ·no_text·tall·
    [3] nav "section-navigation" 87,48 1170x324 @672,210  ·has_text·wide·
      [4] button "Menu" label=menu-toggle 123,213 183x132 @214,279  ·button·has_text·short_text·
```

- **Header:** `visible` or `full`, the screen size, `kb:` with the keyboard height when the keyboard is up, and `n:` with the line count. A `full` header ends with `hint only: not what the user sees`.
- **`[n]`:** the index of the element. `golem probe` and the MCP tools use the same indexes.
- **Type:** the element type, without a Java package (`android.widget.Button` shows as `Button`).
- **Text:** in quotes. A newline shows as `\n`, so each element stays on one line.
- **`label=` and `id=`:** shown when they differ from the text.
- **Bounds:** `x,y wxh`, then `@x,y` for the center.
- **Traits:** between `·` marks, then the state: `[disabled]`, `[checked]`, `[focused]`.

A line is indented under the earlier line whose bounds enclose it and are larger. That is the relation that the `contains` and `inside` selectors use. On the test app, the TOON tree is about 5% of the size of `--output json`.

