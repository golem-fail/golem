import {
  apply,
  createModel,
  frames,
  latestScreenshot,
  overallStatus,
  runStatus,
  title,
} from "./model.mjs";

const model = createModel();
// What the reader chose, kept apart from the model so a re-render keeps it:
// open install logs, and the frame each lane is scrubbed to (none = follow
// the latest).
const ui = { openLogs: new Set(), scrub: new Map() };
// The run's id, as `golem results` lists it, and each failure code's
// fragment (`F404`); the events carry neither.
let runId = null;
let shortId = null;
let codes = {};
fetch("run")
  .then((r) => (r.ok ? r.json() : null))
  .then((info) => {
    runId = info?.id ?? null;
    shortId = info?.short ?? runId;
    codes = info?.codes ?? {};
    schedule();
  })
  .catch(() => {});

const root = document.getElementById("run");
const header = el("header", "summary");
const installs = el("section", "installs");
const notices = el("section", "notices");
const runs = el("section", "runs");
root.append(header, notices, installs, runs);

// Rendering once per frame keeps a long log, which replays as thousands of
// messages on load, from rebuilding the page once per line.
let pending = false;
function schedule() {
  if (pending) return;
  pending = true;
  requestAnimationFrame(() => {
    pending = false;
    render();
  });
}

let connected = false;
// Nothing serves the run any more: `golem serve` ended or timed out.
let stopped = false;
const source = new EventSource("events");
source.addEventListener("stopped", () => {
  stopped = true;
  source.close();
  schedule();
});
source.addEventListener("open", () => {
  connected = true;
  schedule();
});
source.addEventListener("error", () => {
  connected = false;
  schedule();
});
source.addEventListener("message", (message) => {
  let event;
  try {
    event = JSON.parse(message.data);
  } catch {
    return;
  }
  apply(model, event);
  schedule();
});

function render() {
  renderHeader();
  renderNotices();
  renderInstalls();
  renderRuns();
}

const MARK = { running: "●", passed: "✓", failed: "✗" };

// The words the CLI prints, so the page and a terminal read alike. A word
// the CLI has none for is no longer than the CLI's own, and every badge in
// a column is as wide as its longest word, so nothing moves as one changes.
const FLOW_WORDS = {
  planned: "PLAN",
  running: "RUN",
  passed: "PASS",
  failed: "FAIL",
  skipped: "SKIP",
  "not run": "NOT RUN",
};
const STEP_WORDS = {
  running: "…",
  passed: "ok",
  failed: "NG",
  warning: "WARN",
  skipped: "SKIP",
  ignored: "SKIP",
};
const INSTALL_WORDS = {
  running: "…",
  passed: "installed",
  failed: "failed",
  skipped: "skipped",
};

function badge(kind, words, status) {
  return el("span", `badge ${kind} ${status}`, words[status] ?? status);
}

/** A failure code as the CLI prints it (`EF404`): an error's, or with
 * `warning` a warning's. A code the page has no fragment for shows as
 * events name it. */
function codeText(code, warning = false) {
  const fragment = codes[code];
  return fragment ? `${warning ? "W" : "E"}${fragment}` : String(code);
}

function renderHeader() {
  const finished = model.suite.finished;
  const all = [...model.runs.values()];
  const counts = { passed: 0, failed: 0, running: 0 };
  for (const run of all) {
    const status = runStatus(model, run);
    if (status in counts) counts[status] += 1;
  }
  const parts = [];
  if (finished) {
    parts.push(
      `${finished.passed} passed, ${finished.failed} failed, ${finished.skipped} skipped`,
      `in ${duration(finished.durationMs)}`,
    );
  } else if (all.length) {
    parts.push(`${counts.running} running, ${counts.passed} passed, ${counts.failed} failed`);
  }
  const state = stopped
    ? "stopped"
    : finished
      ? "finished"
      : connected
        ? "live"
        : "reconnecting";
  const name = title(model);
  document.title = `${MARK[overallStatus(model)]} ${name} — golem`;
  replace(
    header,
    el("h1", null, name),
    model.startedAt !== null ? el("span", "muted", startTime(model.startedAt)) : "",
    el("span", `badge state ${state}`, state),
    el("span", "muted", parts.join(" ")),
    runId ? idButton() : "",
  );
  stoppedNote.hidden = !stopped;
  stoppedNote.textContent = `This run is no longer served, so the page no longer updates and images not yet shown won't load. Run \`golem serve ${shortId ?? ""}\` and reload to see it again.`;
}

const stoppedNote = el("div", "stopped-note");
stoppedNote.hidden = true;
root.prepend(stoppedNote);

// Kept across renders so its "copied" note isn't wiped by the next event.
let idNode = null;
function idButton() {
  if (!idNode) {
    idNode = el("button", "run-id", shortId);
    idNode.title = `${runId}: click to copy`;
    idNode.addEventListener("click", async () => {
      idNode.textContent = (await copy(runId)) ? "copied" : runId;
      setTimeout(() => {
        idNode.textContent = shortId;
      }, 1500);
    });
  }
  return idNode;
}

/** Put `text` on the clipboard. The Clipboard API needs a secure page,
 * which a daemon reached by its LAN address isn't, so fall back to a
 * selection and the older copy command. */
async function copy(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const area = el("textarea", "offscreen", text);
    document.body.append(area);
    area.select();
    const ok = document.execCommand("copy");
    area.remove();
    return ok;
  }
}

/** When the run started: the time alone today, else with the date. */
function startTime(ms) {
  const at = new Date(ms);
  const today = new Date().toDateString() === at.toDateString();
  return today
    ? at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
    : at.toLocaleString([], { dateStyle: "medium", timeStyle: "short" });
}

function renderNotices() {
  const items = model.notices.map((n) =>
    el("li", null, el("strong", null, n.kind), " ", n.text),
  );
  notices.hidden = items.length === 0;
  if (items.length !== notices.dataset.count * 1) {
    notices.dataset.count = items.length;
    replace(notices, el("h2", null, "Notices"), el("ul", null, ...items));
  }
}

function renderInstalls() {
  installs.hidden = model.installs.length === 0;
  const rows = model.installs.map((install, i) => {
    const key = String(i);
    const open = ui.openLogs.has(key);
    const row = el("div", `install ${install.status}`);
    const title = el(
      "div",
      "install-title",
      badge("install", INSTALL_WORDS, install.status),
      ` ${install.app} on ${install.target}`,
      install.durationMs !== null ? el("span", "muted", ` ${duration(install.durationMs)}`) : "",
    );
    row.append(title);
    if (install.error) row.append(el("div", "muted", install.error));
    if (install.lines.length) {
      const toggle = el(
        "button",
        "link",
        `${open ? "Hide" : "Show"} output (${install.lines.length} lines)`,
      );
      toggle.addEventListener("click", () => {
        if (ui.openLogs.has(key)) ui.openLogs.delete(key);
        else ui.openLogs.add(key);
        render();
      });
      row.append(toggle);
      // The output's DOM exists only while it is open: an iOS rebuild
      // writes thousands of lines.
      if (open) row.append(el("pre", "log", install.lines.join("\n")));
      else if (install.status === "failed") {
        row.append(el("pre", "log", install.lines.slice(-20).join("\n")));
      }
    }
    return row;
  });
  replace(installs, el("h2", null, "Installs"), ...rows);
}

// Lane cards keep their element between renders so a scrubber being
// dragged is not replaced under the pointer.
const laneCards = new Map();

function renderRuns() {
  const cards = [...model.runs.values()].map((run) => {
    const status = runStatus(model, run);
    const card = el(
      "article",
      `run ${status}`,
      el(
        "h2",
        null,
        badge("flow", FLOW_WORDS, status),
        ` ${typeof run.key === "number" ? `#${run.key} ` : ""}${run.label ?? run.flowName ?? ""}`,
      ),
    );
    if (run.unrun) {
      card.append(
        el(
          "div",
          run.unrun.status === "failed" ? "message" : "muted",
          run.unrun.code ? `${codeText(run.unrun.code)}: ${run.unrun.reason}` : run.unrun.reason,
        ),
      );
    }
    const lanes = el("div", "lanes");
    for (const key of run.lanes) lanes.append(laneCard(model.lanes.get(key)));
    card.append(lanes);
    return card;
  });
  const sessions = [...model.lanes.values()].filter((l) => l.run === null);
  if (sessions.length) {
    const lanes = el("div", "lanes");
    for (const lane of sessions) lanes.append(laneCard(lane));
    cards.push(el("article", "run", el("h2", null, "Session"), lanes));
  }
  replace(runs, ...cards);
}

function laneCard(lane) {
  let card = laneCards.get(lane.key);
  if (!card) {
    card = createLaneCard(lane);
    laneCards.set(lane.key, card);
  }
  card.update(lane);
  return card.root;
}

function createLaneCard(lane) {
  const root = el("section", "lane");
  const title = el("h3");
  const shot = el("img", "shot");
  shot.alt = "";
  const placeholder = el("div", "shot placeholder", "No screenshot yet");
  const caption = el("div", "caption muted");
  const scrubber = el("input", "scrubber");
  scrubber.type = "range";
  scrubber.min = "0";
  scrubber.step = "1";
  scrubber.setAttribute("aria-label", "Step");
  const follow = el("button", "link", "Latest");
  const controls = el("div", "controls", scrubber, follow);
  const steps = el("ol", "steps");
  root.append(title, shot, placeholder, controls, caption, steps);

  let current = lane;
  scrubber.addEventListener("input", () => {
    const list = frames(current);
    const frame = list[Number(scrubber.value)];
    if (frame) ui.scrub.set(current.key, frame.afterStep);
    update(current);
  });
  follow.addEventListener("click", () => {
    ui.scrub.delete(current.key);
    update(current);
  });

  function select(afterStep) {
    if (!current.frames.has(afterStep)) return;
    ui.scrub.set(current.key, afterStep);
    update(current);
  }

  function update(next) {
    current = next;
    replace(
      title,
      badge("flow", FLOW_WORDS, next.status),
      ` ${next.device}`,
      next.code ? el("span", "code", ` ${codeText(next.code)}`) : "",
      next.durationMs !== null ? el("span", "muted", ` ${duration(next.durationMs)}`) : "",
    );
    const list = frames(next);
    const chosen = ui.scrub.get(next.key);
    const index = chosen === undefined ? -1 : list.findIndex((f) => f.afterStep === chosen);
    const frame = index >= 0 ? list[index] : null;
    const path = frame ? frame.screenshot : latestScreenshot(next);
    if (path) {
      const src = fileUrl(path);
      if (shot.getAttribute("src") !== src) shot.src = src;
    }
    shot.hidden = !path;
    placeholder.hidden = Boolean(path);
    placeholder.textContent =
      next.status === "running"
        ? "No screenshot yet"
        : "No screenshots: run with --trace for one after each step";

    controls.hidden = list.length < 2;
    scrubber.max = String(Math.max(list.length - 1, 0));
    if (document.activeElement !== scrubber) {
      scrubber.value = String(index >= 0 ? index : list.length - 1);
    }
    follow.disabled = index < 0;

    const shown = frame ? frame.afterStep : null;
    const described = frame ?? (path === list.at(-1)?.screenshot ? list.at(-1) : null);
    caption.textContent = !described
      ? ""
      : described.afterStep === 0
        ? "Before the first step"
        : `After step ${described.afterStep}${stepLabel(next.steps.get(described.afterStep))}`;

    const items = [...next.steps.values()].map((step) => {
      const item = el(
        "li",
        `step ${step.status}${step.index === shown ? " current" : ""}`,
        badge("step", STEP_WORDS, step.status),
        ` ${step.index}. ${step.block} · ${step.action}`,
        step.selector ? el("span", "muted", ` ${step.selector}`) : "",
        step.durationMs !== null ? el("span", "muted", ` ${duration(step.durationMs)}`) : "",
      );
      if (step.message) {
        const code = step.code ? `${codeText(step.code, step.status === "warning")}: ` : "";
        item.append(el("div", `message ${step.status}`, `${code}${step.message}`));
      }
      if (next.frames.has(step.index)) {
        item.classList.add("has-frame");
        item.addEventListener("click", () => select(step.index));
      }
      return item;
    });
    replace(steps, ...items);
    if (next.reason) steps.append(el("li", "message", next.reason));
  }

  return { root, update };
}

function stepLabel(step) {
  if (!step) return "";
  return `: ${step.action}${step.selector ? ` ${step.selector}` : ""}`;
}

/** The URL the daemon serves a run's file at: its absolute path, each
 * segment escaped, under `file/`. */
export function fileUrl(path) {
  return `file/${path
    .replace(/^\/+/, "")
    .split("/")
    .map(encodeURIComponent)
    .join("/")}`;
}

function duration(ms) {
  if (ms === null || ms === undefined) return "";
  if (ms < 1000) return `${ms} ms`;
  const s = ms / 1000;
  if (s < 60) return `${s.toFixed(1)} s`;
  return `${Math.floor(s / 60)} m ${Math.round(s % 60)} s`;
}

/** An element with a class and children; strings become text nodes, so
 * nothing from the log is ever parsed as HTML. */
function el(tag, className, ...children) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  for (const child of children) {
    if (child === "" || child === null || child === undefined) continue;
    node.append(child);
  }
  return node;
}

function replace(node, ...children) {
  node.replaceChildren(...children.filter((c) => c !== "" && c !== null));
}
