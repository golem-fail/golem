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
    // The run's first event, in ms since the epoch.
    startedAt: null,
  };
}

/** Fold one event (a parsed `events.jsonl` line) into `model`. */
export function apply(model, event) {
  model.lastSeq = Math.max(model.lastSeq, event.seq ?? 0);
  const nanos = event.wall_time_unix_nanos;
  if (nanos && (model.startedAt === null || nanos / 1e6 < model.startedAt)) {
    model.startedAt = nanos / 1e6;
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
    }
    model.suite.planned = body.flow_runs ?? [];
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
    if (!run.label) run.label = body.flow_name;
    if (!run.name) run.name = body.flow_name;
    const lane = newLane(model, `${event.seq}`, device, run.key);
    lane.flowName = body.flow_name;
    lane.repeat = body.repeat ?? null;
    run.lanes.push(lane.key);
  },

  FlowFinished(model, device, body) {
    const lane = laneOf(model, device);
    if (!lane) return;
    lane.status = body.success ? "passed" : "failed";
    lane.durationMs = body.duration_ms;
    lane.code = body.code ?? null;
    lane.reason = body.reason ?? null;
  },

  BlockStarted(model, device, body) {
    const lane = laneOrSession(model, device);
    lane.blocks.push({
      name: body.block_name,
      iteration: body.iteration,
      recording: null,
    });
  },

  BlockFinished(model, device, body) {
    const lane = laneOf(model, device);
    if (!lane) return;
    const block = [...lane.blocks]
      .reverse()
      .find((b) => b.name === body.block_name && b.iteration === body.iteration);
    if (block) block.recording = body.recording_path ?? null;
  },

  StepStarted(model, device, body) {
    const lane = laneOrSession(model, device);
    lane.steps.set(body.global_step_index, {
      index: body.global_step_index,
      block: body.block_name,
      action: body.action,
      selector: body.selector_label ?? null,
      status: "running",
      message: null,
      code: null,
      durationMs: null,
      screenshot: null,
    });
  },

  StepFinished(model, device, body) {
    const lane = laneOrSession(model, device);
    const step = lane.steps.get(body.global_step_index);
    if (!step) return;
    const [status, detail] = outcome(body.outcome);
    step.status = status;
    step.message = detail?.message ?? null;
    step.code = detail?.code ?? null;
    step.durationMs = body.duration_ms;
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
    });
  },

  A11yAudit(model, device, body) {
    const lane = laneOf(model, device);
    if (!lane) return;
    const audit = body.audit ?? {};
    lane.a11yIssues += (audit.issues ?? []).length;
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

function installKey(device, app) {
  return `${device}\u0000${app}`;
}

function runFor(model, key) {
  let run = model.runs.get(key);
  if (!run) {
    run = { key, label: null, name: null, flowName: null, lanes: [], unrun: null };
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
    blocks: [],
    steps: new Map(),
    frames: new Map(),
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

/** What the run is, for its page's heading and tab: the flow's name, or
 * how many flows a suite of several ran. */
export function title(model) {
  const names = new Set([...model.runs.values()].map((r) => r.name).filter(Boolean));
  if (names.size === 1) return [...names][0];
  if (names.size > 1) return `${names.size} flows`;
  return model.lanes.size ? "Session" : "Run";
}

/** The whole run's status: `running` until the suite ends. */
export function overallStatus(model) {
  const finished = model.suite.finished;
  if (!finished) return "running";
  return finished.failed > 0 ? "failed" : "passed";
}

/** A lane's `--trace` frames, in step order. */
export function frames(lane) {
  return [...lane.frames.values()].sort((a, b) => a.afterStep - b.afterStep);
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
export function summary(model) {
  const runs = [...model.runs.values()].map((run) => ({
    key: run.key,
    label: run.label,
    status: runStatus(model, run),
    reason: run.unrun?.reason ?? null,
    code: run.unrun?.code ?? null,
    lanes: run.lanes.map((k) => laneSummary(model.lanes.get(k))),
  }));
  const sessions = [...model.lanes.values()]
    .filter((l) => l.run === null)
    .map(laneSummary);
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

function laneSummary(lane) {
  return {
    device: lane.device,
    flow: lane.flowName,
    status: lane.status,
    steps: [...lane.steps.values()].map((s) => [s.index, s.status]),
    frames: frames(lane).map((f) => f.afterStep),
    latest: latestScreenshot(lane),
  };
}
