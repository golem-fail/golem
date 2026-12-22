// A run's events, folded into what the page shows. No DOM here: the page
// renders the model, and tests feed it event logs.

/** An empty model. */
export function createModel() {
  return {
    suite: { planned: [], finished: null },
    // Flow runs by key: the `flow_run` number, or a synthetic key for a
    // flow started without one.
    runs: new Map(),
    // Lanes by key, one per device a flow run drives.
    lanes: new Map(),
    // Each device's current lane: later events from the device belong to it.
    current: new Map(),
    installs: [],
    openInstall: new Map(),
    notices: [],
    lastSeq: 0,
    // The run's first event and its latest, in ms since the epoch. The
    // latest stands for "now" in a live run: it is the daemon's clock, not
    // the browser's.
    startedAt: null,
    latestAt: null,
  };
}

/** Fold one event (a parsed `events.jsonl` line) into `model`. */
export function apply(model, event) {
  model.lastSeq = Math.max(model.lastSeq, event.seq ?? 0);
  const nanos = event.wall_time_unix_nanos;
  if (nanos && (model.startedAt === null || nanos / 1e6 < model.startedAt)) {
    model.startedAt = nanos / 1e6;
  }
  if (nanos && (model.latestAt === null || nanos / 1e6 > model.latestAt)) {
    model.latestAt = nanos / 1e6;
  }
  const device = event.device_id;
  const kind = event.kind;
  if (typeof kind === "string") return;
  const [name] = Object.keys(kind);
  const body = kind[name];
  const handler = HANDLERS[name];
  if (handler) handler(model, device, body, event);
  else if (NOTICES[name]) notice(model, device, name, NOTICES[name](body));
  if (UNRUN[name] && body.flow_run != null) {
    const run = runFor(model, body.flow_run);
    if (!run.name) run.name = body.flow_name;
    run.unrun = { status: UNRUN[name], reason: body.reason, code: body.code ?? null };
  }
}

// A flow run that did not run: skipped on purpose, or stopped by a
// failure before it could start. Without a run number (an older log) it
// can't be placed on its run, so it is listed as a notice.
const UNRUN = { FlowSkipped: "skipped", FlowCouldNotRun: "failed" };

const NOTICES = {
  FlowSkipped: (b) => (b.flow_run == null ? `${b.flow_name}: ${b.reason}` : undefined),
  FlowCouldNotRun: (b) => (b.flow_run == null ? `${b.flow_name}: ${b.reason}` : undefined),
  FlowParseFailed: (b) => `${b.path}: ${b.error}`,
  SlotSetupFailed: (b) => `${b.slot_label}: ${b.reason}`,
  HostDiagnostic: (b) => b.message,
  RegistrationError: (b) => b.message ?? b.reason ?? b.error,
  DeviceSettingsWarning: (b) => b.message ?? b.reason,
  DeviceCleanupWarning: (b) => b.message ?? b.reason,
  InstallCacheFileBroken: (b) => b.reason ?? b.error,
  InstallCacheWriteFailed: (b) => b.error ?? b.reason,
};

function notice(model, device, kind, text) {
  if (text === undefined && UNRUN[kind]) return;
  model.notices.push({ device, kind, text: text ?? kind });
}

const HANDLERS = {
  SuitePlanned(model, _device, body) {
    for (const line of body.flow_runs ?? []) {
      const m = /^#(\d+)\s+(.*)$/.exec(line);
      if (!m) continue;
      const run = runFor(model, Number(m[1]));
      run.label = m[2];
      // "<name>: <devices> apps=[…]"; a name may itself hold ": ".
      const cut = m[2].lastIndexOf(": ");
      run.name = cut > 0 ? m[2].slice(0, cut) : m[2];
      if (cut > 0) run.target = m[2].slice(cut + 2).replace(/\s+apps=\[.*\]$/, "");
    }
    model.suite.planned = body.flow_runs ?? [];
    // Each flow's name and repeat as it will start, for its chart before then.
    (body.flows ?? []).forEach((flow, i) => {
      const run = runFor(model, i + 1);
      run.flowName ??= flow.name;
      run.repeat ??= flow.repeat ?? null;
    });
  },

  SuiteFinished(model, _device, body) {
    model.suite.finished = {
      passed: body.passed,
      failed: body.failed,
      skipped: body.skipped,
      durationMs: body.duration_ms,
    };
  },

  FlowStarted(model, device, body, event) {
    const runKey = body.flow_run ?? `flow ${event.seq}`;
    const run = runFor(model, runKey);
    run.flowName = body.flow_name;
    run.path = body.path ?? run.path;
    if (!run.label) run.label = body.flow_name;
    if (!run.name) run.name = body.flow_name;
    const lane = newLane(model, `${event.seq}`, device, run.key);
    lane.startedAt = at(event);
    lane.flowName = body.flow_name;
    lane.repeat = body.repeat ?? null;
    run.lanes.push(lane.key);
  },

  FlowFinished(model, device, body, event) {
    const lane = laneOf(model, device);
    if (!lane) return;
    lane.endedAt = at(event);
    lane.status = body.success ? "passed" : "failed";
    lane.durationMs = body.duration_ms;
    lane.code = body.code ?? null;
    lane.reason = body.reason ?? null;
    lane.seed = body.seed ?? null;
  },

  BlockStarted(model, device, body, event) {
    const lane = laneOrSession(model, device);
    if (lane.startedAt === null) lane.startedAt = at(event);
    lane.blocks.push({
      name: body.block_name,
      // Its place among the flow's `[[block]]`s, as the Flow tab charts them.
      index: body.block_index ?? null,
      iteration: body.iteration,
      // Which part of its branch sent the flow on, once it has.
      taken: null,
      startedAt: at(event),
      endedAt: null,
      recording: null,
      // Its accessibility audits: each one's issues, numbered as its marked
      // screenshot numbers them, and that screenshot.
      audits: [],
    });
  },

  BlockFinished(model, device, body, event) {
    const lane = laneOf(model, device);
    if (!lane) return;
    const block = [...lane.blocks]
      .reverse()
      .find((b) => b.name === body.block_name && b.iteration === body.iteration);
    if (!block) return;
    block.recording = body.recording_path ?? null;
    block.endedAt = at(event);
  },

  BranchTaken(model, device, body) {
    const lane = laneOf(model, device);
    const block = lane && [...lane.blocks].reverse().find((b) => b.name === body.block_name && b.iteration === body.iteration);
    if (block) block.taken = body.taken;
  },

  StepStarted(model, device, body, event) {
    const lane = laneOrSession(model, device);
    lane.steps.set(body.global_step_index, {
      index: body.global_step_index,
      block: body.block_name,
      // Its place in `lane.blocks`: a block run twice is two groups.
      blockAt: lane.blocks.length - 1,
      inBlock: body.step_index_in_block ?? null,
      action: body.action,
      selector: body.selector_label ?? null,
      status: "running",
      message: null,
      code: null,
      durationMs: null,
      screenshot: null,
      startedAt: at(event),
      endedAt: null,
      retries: 0,
      treeStats: null,
      substeps: [],
    });
    lane.lastStep = body.global_step_index;
  },

  // A substep names no step: it is the device's step started last, as the
  // CLI groups them. A settle can follow the step's end, and stays with it.
  Substep(model, device, body, event) {
    const lane = laneOrSession(model, device);
    const step = lane.steps.get(lane.lastStep);
    if (!step || !body || typeof body !== "object") return;
    const [kind, fields] = Object.entries(body)[0] ?? [];
    if (!kind) return;
    step.substeps.push({ kind, ...fields, at: at(event) });
  },

  StepFinished(model, device, body, event) {
    const lane = laneOrSession(model, device);
    const step = lane.steps.get(body.global_step_index);
    if (!step) return;
    step.endedAt = at(event);
    const [status, detail] = outcome(body.outcome);
    step.status = status;
    step.message = detail?.message ?? null;
    step.code = detail?.code ?? null;
    step.durationMs = body.duration_ms;
    step.retries = body.retry_count ?? 0;
    step.treeStats = body.tree_stats?.fetches ? body.tree_stats : null;
    if (body.screenshot_path) {
      step.screenshot = body.screenshot_path;
      lane.evidence = body.screenshot_path;
    }
  },

  TraceCaptured(model, device, body) {
    const lane = laneOrSession(model, device);
    lane.frames.set(body.after_step ?? 0, {
      afterStep: body.after_step ?? 0,
      screenshot: body.screenshot_path,
      tree: body.tree_path,
      screen: body.screen ?? null,
    });
    if (body.screen) lane.screen = body.screen;
  },

  // A frame taken because a tab showed the run, as a trace frame without
  // its tree.
  LiveFrame(model, device, body) {
    HANDLERS.TraceCaptured(model, device, { ...body, tree_path: null });
  },

  A11yAudit(model, device, body) {
    const lane = laneOf(model, device);
    if (!lane) return;
    const audit = body.audit ?? {};
    const issues = (audit.issues ?? []).map((i, at) => ({
      number: at + 1,
      severity: i.severity ?? "warning",
      message: i.message ?? i.check_id ?? "",
    }));
    lane.a11yIssues += issues.length;
    const block = lane.blocks.at(-1);
    if (block && issues.length) {
      block.audits.push({ issues, screenshot: audit.screenshot_path ?? null });
    }
    if (audit.screenshot_path) lane.a11yShot = audit.screenshot_path;
  },

  InstallStarted(model, device, body) {
    const install = {
      device,
      app: body.app_name,
      bundle: body.bundle_id,
      target: body.target,
      status: "running",
      lines: [],
      durationMs: null,
      error: null,
    };
    model.installs.push(install);
    model.openInstall.set(installKey(device, body.app_name), install);
  },

  InstallOutput(model, device, body) {
    const install = model.openInstall.get(installKey(device, body.app_name));
    if (install) install.lines.push(body.line);
  },

  InstallFinished(model, device, body) {
    const key = installKey(device, body.app_name);
    const install = model.openInstall.get(key);
    if (!install) return;
    model.openInstall.delete(key);
    install.status = body.success ? "passed" : "failed";
    install.durationMs = body.duration_ms;
    install.error = body.error ?? null;
  },

  InstallSkipped(model, device, body) {
    model.installs.push({
      device,
      app: body.app_name,
      bundle: body.bundle_id,
      target: body.target,
      status: "skipped",
      lines: [],
      durationMs: null,
      error: body.reason,
    });
  },
};

/** When an event happened, in ms since the epoch; null if the log omits it. */
function at(event) {
  const nanos = event.wall_time_unix_nanos;
  return nanos ? nanos / 1e6 : null;
}

function installKey(device, app) {
  return `${device}\u0000${app}`;
}

function runFor(model, key) {
  let run = model.runs.get(key);
  if (!run) {
    run = {
      key,
      label: null,
      name: null,
      flowName: null,
      // Its repeat, from the plan, until a lane says.
      repeat: null,
      target: null,
      path: null,
      lanes: [],
      unrun: null,
    };
    model.runs.set(key, run);
  }
  return run;
}

function newLane(model, key, device, runKey) {
  const lane = {
    key,
    device,
    run: runKey,
    flowName: null,
    repeat: null,
    status: "running",
    durationMs: null,
    code: null,
    reason: null,
    seed: null,
    startedAt: null,
    endedAt: null,
    blocks: [],
    steps: new Map(),
    lastStep: null,
    frames: new Map(),
    // The device's screen as the latest frame gave it, for a screenshot
    // that came without one.
    screen: null,
    evidence: null,
    a11yShot: null,
    a11yIssues: 0,
  };
  model.lanes.set(key, lane);
  model.current.set(device, key);
  return lane;
}

function laneOf(model, device) {
  const key = model.current.get(device);
  return key === undefined ? null : model.lanes.get(key);
}

/** The device's lane, or, in a session (which starts no flow), a lane of
 * its own. */
function laneOrSession(model, device) {
  return laneOf(model, device) ?? newLane(model, `session ${device}`, device, null);
}

function outcome(value) {
  if (typeof value === "string") return [STATUS[value] ?? value.toLowerCase(), null];
  const [name] = Object.keys(value);
  return [STATUS[name] ?? name.toLowerCase(), value[name]];
}

const STATUS = {
  Success: "passed",
  Warning: "warning",
  Failed: "failed",
  Skipped: "skipped",
  Ignored: "ignored",
};

/** A run's status, from its lanes: `planned` before any starts. */
export function runStatus(model, run) {
  const lanes = run.lanes.map((k) => model.lanes.get(k));
  if (run.unrun?.status === "failed") return "failed";
  if (lanes.length === 0) {
    if (run.unrun) return run.unrun.status;
    return model.suite.finished ? "not run" : "planned";
  }
  if (lanes.some((l) => l.status === "failed")) return "failed";
  if (lanes.every((l) => l.status === "passed")) return "passed";
  return "running";
}

/** What the run is, for its page's heading and tab: its flows' names, the
 * first two and how many more. */
export function title(model) {
  const names = [...new Set([...model.runs.values()].map((r) => r.name).filter(Boolean))];
  if (names.length > 2) return `${names[0]}, ${names[1]} and ${names.length - 2} more`;
  if (names.length) return names.join(", ");
  return model.lanes.size ? "Session" : "Run";
}

/** How many flow runs have each status. */
export function counts(model) {
  const all = { passed: 0, failed: 0, skipped: 0, running: 0, planned: 0, "not run": 0 };
  for (const run of model.runs.values()) all[runStatus(model, run)] += 1;
  return all;
}

/** Where a run went wrong, for the page to show first: its first failed
 * step, else its failure without one. Null for a run that has not failed. */
export function failure(model, run) {
  if (run.unrun?.status === "failed") {
    return { lane: null, step: null, code: run.unrun.code, message: run.unrun.reason };
  }
  for (const key of run.lanes) {
    const lane = model.lanes.get(key);
    if (lane.status !== "failed") continue;
    const step = [...lane.steps.values()].find((s) => s.status === "failed") ?? null;
    return {
      lane,
      step,
      code: step?.code ?? lane.code,
      message: step?.message ?? lane.reason ?? "Failed",
    };
  }
  return null;
}

/** The whole run's status: `running` until the suite ends. */
export function overallStatus(model) {
  const finished = model.suite.finished;
  if (!finished) return "running";
  return finished.failed > 0 ? "failed" : "passed";
}

/** Where `[start, end]` falls within `[from, to]`, as fractions of it: its
 * offset and its width. An end not reached yet is `now`. Null when a time
 * is missing. */
export function span(start, end, from, to, now) {
  const stop = end ?? now;
  const until = to ?? now;
  if ([start, stop, from, until].some((t) => t === null || t === undefined)) return null;
  const whole = until - from;
  if (whole <= 0) return null;
  const clamp = (x) => Math.min(Math.max(x, 0), 1);
  const offset = clamp((start - from) / whole);
  return { offset, width: clamp((stop - from) / whole) - offset };
}

/** A lane's `--trace` frames, in step order. */
export function frames(lane) {
  return [...lane.frames.values()].sort((a, b) => a.afterStep - b.afterStep);
}

/** The steps of the running block that have not run yet, from the flow's
 * chart: what the flow file says comes after the running step. */
export function pendingSteps(lane, chart) {
  if (lane.status !== "running" || !chart) return [];
  const last = lane.steps.get(lane.lastStep);
  const block = last && lane.blocks[last.blockAt];
  const steps = block && block.index !== null ? chart.blocks[block.index]?.steps : null;
  if (!steps || last.inBlock === null) return [];
  return steps.slice(last.inBlock + 1);
}

/** The frame showing the screen step `n` acted on: the latest before it. */
export function frameBefore(lane, n) {
  return frames(lane).findLast((f) => f.afterStep < n) ?? null;
}

/** A lane's screens, each numbered by the step that acted on it: the frame
 * after step `k` is the screen step `k + 1` found. The last, once the lane
 * ended, is `end`: no step acted on it. */
export function screens(lane) {
  return frames(lane).map((frame) => ({
    at: frame.afterStep + 1,
    frame,
    end: !lane.steps.has(frame.afterStep + 1) && lane.status !== "running",
  }));
}

/** The screen step `n` acted on, and whether it is that screen exactly:
 * with no frame right before the step, it is an older one. */
export function screenFor(lane, n) {
  const frame = frameBefore(lane, n);
  return frame && { frame, exact: frame.afterStep === n - 1 };
}

/** What step `step` did on the screen, in the device's coordinates, to draw
 * over the screen it acted on: the element it matched (`match`), the other
 * matches (`other`), where it touched (`touch`), the paths its fingers took
 * (`path`, numbered when a scroll took several) and a pinch's centre and
 * scale. An assertion matches without touching. A step that scrolled
 * found and touched its element on a screen no frame shows, so it draws
 * only its scrolls. */
export function overlay(step) {
  const shapes = [];
  let match = null;
  let others = [];
  const scrolls = [];
  for (const s of step?.substeps ?? []) {
    if (scrolls.length && s.kind !== "ScrollAttempt") continue;
    switch (s.kind) {
      case "ElementResolved":
        match = s.bounds;
        others = [];
        break;
      case "AmbiguousMatch":
        others = s.other_bounds ?? [];
        break;
      case "Tap":
      case "DoubleTap":
      case "LongPress":
        match ??= s.element_bounds ?? null;
        shapes.push({ shape: "touch", at: s.point });
        break;
      case "TextInput":
        if (s.field_bounds) match = s.field_bounds;
        break;
      case "Swipe":
        shapes.push({ shape: "path", points: s.path?.length ? s.path : [s.from, s.to] });
        break;
      case "ScrollAttempt":
        // What was matched before the first scroll is off the screen.
        if (!scrolls.length) {
          match = null;
          others = [];
          shapes.length = 0;
        }
        scrolls.push([s.from, s.to]);
        break;
      case "Pinch":
        match ??= s.element_bounds ?? null;
        shapes.push({ shape: "pinch", center: s.center, scale: s.scale });
        break;
      case "Gesture":
        match ??= s.element_bounds ?? null;
        for (const points of s.fingers) shapes.push({ shape: "path", points });
        break;
    }
  }
  const several = scrolls.length > 1;
  return [
    ...(match ? [{ shape: "match", rect: match }] : []),
    ...others.map((rect) => ({ shape: "other", rect })),
    ...scrolls.map((points, i) => ({
      shape: "path",
      points,
      label: several ? String(i + 1) : null,
      faded: i < scrolls.length - 1,
    })),
    ...shapes,
  ];
}

/** The screenshot that best shows where a lane is now: the failed step's,
 * else its latest trace frame, else its latest accessibility audit's. */
export function latestScreenshot(lane) {
  if (lane.evidence) return lane.evidence;
  const all = frames(lane);
  if (all.length) return all[all.length - 1].screenshot;
  return lane.a11yShot;
}

/** A summary for tests and debugging: plain data, no Maps. */
// A step slower than this, that passed, is tagged SLOW, as `golem run` does.
const SLOW_MS = 5000;

/** The tags `golem run` puts on a step's line: RETRY, SLOW and a
 * companion's recovery. */
export function stepTags(step) {
  const tags = [];
  if (step.retries > 0) tags.push({ text: `RETRY ${step.retries}`, tone: "warning" });
  if (step.status === "passed" && step.durationMs > SLOW_MS) tags.push({ text: "SLOW", tone: "warning" });
  let restartMs = 0;
  let stalled = false;
  for (const sub of step.substeps) {
    if (sub.kind === "CompanionRestarted") restartMs += sub.reconnect_ms ?? 0;
    if (sub.kind === "CompanionBusy") stalled = true;
  }
  if (restartMs > 0) tags.push({ text: `companion restart ${(restartMs / 1000).toFixed(1)}s`, tone: "warning" });
  else if (stalled) tags.push({ text: "companion stalled", tone: "warning" });
  return tags;
}

const ARROWS = { Down: "↓", Up: "↑", Left: "←", Right: "→" };
const xy = (p) => (p ? `(${p.x},${p.y})` : "(?,?)");
const nodes = (t) =>
  t?.fetches ? `{${t.fetches} trees, ${t.min_nodes === t.max_nodes ? t.max_nodes : `${t.min_nodes}~${t.max_nodes}`} nodes}` : "";

/** ` 120ms`, or nothing for a run recorded before the substep had one. */
const ms = (d) => (d === undefined ? "" : ` ${d}ms`);

/** One substep as `golem run --verbose` words it, and its tone: `failed`,
 * `warning`, or plain. */
export function substepText(sub) {
  const f = sub;
  switch (sub.kind) {
    case "ElementResolved": {
      const b = f.bounds ?? {};
      return { text: `element_resolved "${f.selector}" bounds=(${b.x},${b.y},${b.width},${b.height}) tap=${xy(f.tap_point)}${ms(f.duration_ms)}` };
    }
    case "ElementNotFound":
      return { text: `element_not_found "${f.selector}" after ${f.duration_ms || f.timeout_ms}ms`, tone: "failed" };
    case "Tap":
      return { text: `tap ${xy(f.point)}` };
    case "DoubleTap":
      return { text: `double_tap ${xy(f.point)}` };
    case "LongPress":
      return { text: `long_press ${xy(f.point)} ${f.duration_ms}ms` };
    case "TextInput":
      return { text: `text_input "${f.text}"${ms(f.duration_ms)}` };
    case "Backspace":
      return { text: `backspace ×${f.count}` };
    case "Swipe":
      return { text: `swipe ${(f.path?.length ? f.path : [f.from, f.to]).map(xy).join("→")}` };
    case "Pinch":
      return { text: `pinch ×${f.scale} at ${xy(f.center)}` };
    case "Gesture":
      return { text: `gesture, ${f.fingers.length} finger${f.fingers.length === 1 ? "" : "s"}` };
    case "ScrollStarted":
      return { text: `scroll_started "${f.selector}" direction=${f.direction}` };
    case "ScrollAttempt": {
      const result = f.result;
      const word =
        typeof result === "string"
          ? {
              PageScrolled: "page scrolled",
              InnerScrollableDetected: `inner scrollable consumed swipe → switching to preset ${f.strategy_index + 2}`,
              ContainerAdvanced: "container advanced",
              BoundaryReached: "boundary reached",
            }[result] ?? result
          : result?.Stall
            ? `stall ${result.Stall.count}/${result.Stall.max}`
            : "";
      const label = f.container ? "container" : `preset ${f.strategy_index + 1}`;
      return { text: `[scroll] ${ARROWS[f.direction] ?? "?"} ${label} ${xy(f.from)}→${xy(f.to)} → ${word} ${nodes(f.tree_stats)}`.trimEnd() };
    }
    case "ScrollFound":
      return { text: `scroll_found "${f.selector}" at ${xy(f.position)} after ${f.total_attempts} attempts` };
    case "ScrollDirectionReversed":
      return { text: `scroll_reversed →${f.to_direction} ${f.reason}` };
    case "ScrollStrategySwitch":
      return { text: `scroll_preset_switch →${f.to_index + 1} ${f.reason}` };
    case "AssertionMismatch":
      return {
        text: `assertion_mismatch ${f.expected}${f.actual === null || f.actual === undefined ? "" : `, found "${f.actual}"`}`,
        tone: "failed",
      };
    case "AlertFound":
      return { text: f.text ? `alert_found "${f.text}"` : "alert_found" };
    case "RetryAttempt":
      return { text: `retry ${f.attempt}/${f.max} delay=${f.delay_ms}ms: ${f.error}`, tone: "warning" };
    case "HttpRequest":
      return { text: `http ${f.method} ${f.url} → ${f.status ?? "?"} [${f.duration_ms}ms]` };
    case "BashCommand":
      return { text: `bash "${f.command}" exit=${f.exit_code ?? "?"} [${f.duration_ms}ms]` };
    case "PostSettle":
      return { text: `post_settle ${f.action} ${f.duration_ms}ms (${f.stable ? "stable" : "timeout, still animating"})` };
    case "AppLaunch":
      return { text: `app_launch bundle=${f.bundle} ${f.duration_ms}ms` };
    case "AppStop":
      return { text: `app_stop bundle=${f.bundle}` };
    case "DriverWarning":
      return { text: `[warning] ${f.message}`, tone: "warning" };
    case "CompanionRestarted":
      return { text: `[recovered] companion restart ${f.attempt}/${f.max} (reconnect ${f.reconnect_ms}ms)`, tone: "warning" };
    case "CompanionBusy":
      return { text: `[recovered] companion busy, took requests again after ${f.waited_ms}ms`, tone: "warning" };
    case "AmbiguousMatch":
      return { text: `ambiguous_match ${f.count} matches, picked "${f.picked}"${f.others?.length ? `, not ${f.others.map((o) => `"${o}"`).join(", ")}` : ""}`, tone: "warning" };
    case "AlertButton":
      return { text: `alert button "${f.label}" by ${f.rule}` };
    case "Screenshot":
      return { text: `screenshot ${f.path}` };
    case "BarrierAborted":
      return { text: `barrier aborted after ${f.step_count} steps`, tone: "failed" };
    default:
      return { text: sub.kind };
  }
}

/** Where `lane` went through `chart` (a flow's chart, as the server gives
 * it): each block's state, by index (`passed`, `failed`, `running`, or
 * `skipped` for one whose `where` missed the device; a block not listed
 * never ran), and the indices of the chart's edges it followed. */
export function flowPath(lane, chart) {
  const blocks = new Map();
  const edges = new Set();
  const out = (from, node) => chart.edges.map((e, i) => [e, i]).filter(([e]) => e.from.node === node && e.from.index === from);
  // From block `from`'s steps to where the flow went, as its branch decided.
  const leave = (from, taken) => {
    const own = out(from, "block").filter(([e]) => e.kind !== "skip");
    const decide = own.find(([e]) => e.kind === "decide");
    if (!decide) return own[0] ?? null;
    edges.add(decide[1]);
    const arms = out(from, "branch");
    if (taken?.by === "arm") return arms.find(([e]) => e.kind === "arm" && e.index === taken.index) ?? null;
    if (taken?.by) return arms.find(([e]) => e.kind === taken.by) ?? null;
    return null;
  };
  // On from `at` to `until` past each block whose `where` missed and each
  // `run_flow` block, which reports no start of its own: its child flow's
  // blocks report theirs. A `run_flow` block still going is left `here`.
  const pass = (at, until, here) => {
    const seen = new Set();
    while (at !== until && at !== null && at !== undefined && !seen.has(at)) {
      seen.add(at);
      const block = chart.blocks[at];
      let on;
      if (block?.where && !block.run_flow) {
        blocks.set(at, "skipped");
        on = out(at, "block").find(([e]) => e.kind === "skip") ?? out(at, "block").find(([e]) => e.kind === "fall");
      } else if (block?.run_flow) {
        if (until === undefined && here) {
          blocks.set(at, here);
          return;
        }
        blocks.set(at, "passed");
        on = leave(at, null);
      } else {
        return;
      }
      if (!on) return;
      edges.add(on[1]);
      at = on[0].to;
    }
  };
  // A child flow's blocks are numbered in its own file: keep the blocks
  // this chart has.
  const own = (b) => b.index !== null && chart.blocks[b.index]?.name === b.name;
  const ran = lane.blocks.filter(own);
  // Still inside (or failed inside) a child flow: in the `run_flow` block.
  const inChild = lane.blocks.length > 0 && !own(lane.blocks.at(-1));
  const laneState = lane.status === "running" ? "running" : lane.status === "failed" ? "failed" : "passed";
  if (ran.length) pass(chart.entry, ran[0].index);
  else if (inChild) pass(chart.entry, undefined, laneState);
  ran.forEach((b, i) => {
    const last = i === ran.length - 1;
    const ending = last && !inChild;
    const state = !ending || b.endedAt !== null ? "passed" : laneState;
    if (blocks.get(b.index) !== "failed") blocks.set(b.index, ending && lane.status === "failed" ? "failed" : state);
    const then = last ? (inChild ? undefined : null) : ran[i + 1].index;
    // A `for_each` block's next row re-enters it with no branch decided.
    if (then === b.index && !b.taken) return;
    if (ending && lane.status !== "passed") return;
    const e = leave(b.index, b.taken);
    if (!e) return;
    edges.add(e[1]);
    pass(e[0].to, then, laneState);
  });
  return { blocks, edges };
}

export function summary(model) {
  const runs = [...model.runs.values()].map((run) => ({
    key: run.key,
    label: run.label,
    target: run.target,
    flow: run.flowName,
    repeat: run.repeat,
    status: runStatus(model, run),
    failure: failureSummary(failure(model, run)),
    reason: run.unrun?.reason ?? null,
    code: run.unrun?.code ?? null,
    lanes: run.lanes.map((k) => laneSummary(model.lanes.get(k), model.latestAt)),
  }));
  const sessions = [...model.lanes.values()]
    .filter((l) => l.run === null)
    .map((l) => laneSummary(l, model.latestAt));
  return {
    runs,
    sessions,
    installs: model.installs.map((i) => ({
      device: i.device,
      app: i.app,
      status: i.status,
      lines: i.lines.length,
    })),
    notices: model.notices.map((n) => n.kind),
    finished: model.suite.finished,
    title: title(model),
    status: overallStatus(model),
    startedAt: model.startedAt,
  };
}

function failureSummary(f) {
  return f && { step: f.step?.index ?? null, code: f.code, message: f.message };
}

function laneSummary(lane, now) {
  const round = (where) =>
    where && { offset: +where.offset.toFixed(3), width: +where.width.toFixed(3) };
  return {
    // Each block within the flow, and its steps within it.
    timeline: lane.blocks.map((b) => ({
      block: b.name,
      span: round(span(b.startedAt, b.endedAt, lane.startedAt, lane.endedAt, now)),
      steps: [...lane.steps.values()]
        .filter((s) => lane.blocks[s.blockAt] === b)
        .map((s) => round(span(s.startedAt, s.endedAt, b.startedAt, b.endedAt, now))),
    })),
    device: lane.device,
    flow: lane.flowName,
    status: lane.status,
    steps: [...lane.steps.values()].map((s) => [s.index, s.status]),
    // A step's tags, then each substep as the viewer words it.
    details: [...lane.steps.values()]
      .filter((s) => s.substeps.length || stepTags(s).length)
      .map((s) => [s.index, stepTags(s).map((t) => t.text), s.substeps.map((x) => substepText(x).text)]),
    frames: frames(lane).map((f) => f.afterStep),
    screens: screens(lane).map((s) => (s.end ? "end" : s.at)),
    // The screen each step acted on: the step its frame came after, and
    // whether that was the step right before.
    actedOn: [...lane.steps.keys()].map((n) => {
      const s = screenFor(lane, n);
      return [n, s && s.frame.afterStep, s?.exact ?? null];
    }),
    screen: lane.screen,
    overlays: [...lane.steps.values()].map((s) => [s.index, overlay(s)]).filter(([, o]) => o.length),
    a11y: lane.blocks.flatMap((b) =>
      b.audits.map((a) => ({
        block: b.name,
        issues: a.issues.map((i) => i.number),
        shot: a.screenshot,
      })),
    ),
    latest: latestScreenshot(lane),
  };
}
