import {
  flowPath,
  stepTags,
  substepText,
  apply,
  counts,
  createModel,
  failure,
  latestScreenshot,
  overlay,
  pendingSteps,
  screenFor,
  screens,
  overallStatus,
  runStatus,
  span,
  title,
} from "./model.mjs";

const model = createModel();
// What the reader chose, kept apart from the model so a re-render keeps it:
// the flow run shown (none = the page picks), the list's filter, the tab,
// open install logs, and the frame each lane is scrubbed to (none = follow
// the latest).
const ui = {
  selected: null,
  filter: "all",
  tab: "steps",
  openLogs: new Set(),
  // By `laneId`, so a frame named in the URL can wait for its lane.
  scrub: new Map(),
  // The lanes, by `laneId`, whose scrubbed step shows the screen before it
  // with what the step did drawn over it, not the screen after it.
  before: new Set(),
  // Whether a step's matches, touches and swipes are drawn over its screen.
  overlay: true,
  // The block to bring into view: `<laneId>|<block>`, the block by its
  // place in the device's flow from 1.
  focus: null,
  // The image open in the viewer: `{device, n}`, the device by its place
  // from 1 and `n` the step on the Steps tab, the marked screenshot from 1
  // on the Accessibility tab.
  view: null,
  // Steps the reader opened or closed, by `<laneId>|<step>`; the rest show
  // their substeps only if they failed.
  openSteps: new Map(),
  // The Flow tab: the file as `readable` or `toml`, the device whose path
  // the chart shows (by its place from 1), and the block picked on it.
  flowView: "readable",
  flowDevice: "1",
  flowBlock: null,
};

// The reader's choices live in the URL's fragment too, so a reload or a
// shared link opens the same view: `#run=3&filter=failed&tab=a11y&step=2`,
// with the step as `<device>.<step>` when the run has several devices.
// The fragment, not a query, as it never reaches the daemon.
let scrollPending = false;
// A step or block the URL named without its run: `[device, step]` pairs, and
// `<device>|<block>`.
let unplaced = [];
let unplacedBlock = null;
// Whether `ui.focus` still has to be scrolled to, and smoothly: a jump the
// reader asked for slides, a URL loaded lands.
let focusPending = false;
let focusSmooth = false;

function readHash() {
  const params = new URLSearchParams(location.hash.slice(1));
  const run = params.get("run");
  ui.selected = run === null ? null : /^\d+$/.test(run) ? Number(run) : run;
  ui.filter = params.get("filter") ?? "all";
  ui.tab = params.get("tab") ?? "steps";
  ui.scrub = new Map();
  ui.after = new Set();
  ui.overlay = params.get("overlay") !== "off";
  const block = /^(?:(\d+)\.)?(\d+)$/.exec(params.get("block") ?? "");
  ui.focus = block && ui.selected !== null ? `${ui.selected}|${block[1] ?? 1}|${block[2]}` : null;
  focusPending = block !== null;
  unplacedBlock = null;
  // Without `run`, the run the page picks takes them, once it knows it.
  unplaced = [];
  for (const step of params.getAll("step")) {
    const m = /^(?:(\d+)\.)?(\d+)(a?)$/.exec(step);
    if (!m) continue;
    if (ui.selected === null) unplaced.push([m[1] ?? "1", Number(m[2]), m[3] === "a"]);
    else scrubTo(`${ui.selected}|${m[1] ?? 1}`, Number(m[2]), m[3] === "a");
    scrollPending = true;
  }
  if (block && ui.selected === null) unplacedBlock = `${block[1] ?? 1}|${block[2]}`;
  const view = /^(?:(\d+)\.)?(\d+)$/.exec(params.get("view") ?? "");
  ui.view = view ? { device: view[1] ?? "1", n: Number(view[2]) } : null;
  ui.flowView = params.get("file") === "toml" ? "toml" : "readable";
  ui.flowDevice = /^\d+$/.test(params.get("path") ?? "") ? params.get("path") : "1";
}

/** Show lane `id` at step `step`: the screen it acted on, or with `after`
 * the screen after it. */
function scrubTo(id, step, after = false) {
  ui.scrub.set(id, step);
  if (after) ui.after.add(id);
  else ui.after.delete(id);
}

/** Put the view in the URL: a new history entry for another run, so Back
 * returns to the last, else in place of the current one. */
function writeHash(push = false) {
  const params = new URLSearchParams();
  if (ui.selected !== null) params.set("run", String(ui.selected));
  if (ui.filter !== "all") params.set("filter", ui.filter);
  if (ui.tab !== "steps") params.set("tab", ui.tab);
  if (ui.selected !== null) {
    const prefix = `${ui.selected}|`;
    const mine = [...ui.scrub].filter(([k]) => k.startsWith(prefix));
    for (const [key, step] of mine) {
      const device = key.slice(prefix.length);
      const at = `${step}${ui.after.has(key) ? "a" : ""}`;
      params.append("step", mine.length > 1 || device !== "1" ? `${device}.${at}` : at);
    }
  }
  if (!ui.overlay) params.set("overlay", "off");
  if (ui.focus !== null && ui.focus.startsWith(`${ui.selected}|`)) {
    const [, device, block] = ui.focus.split("|");
    params.set("block", device === "1" ? block : `${device}.${block}`);
  }
  if (ui.view) params.set("view", ui.view.device === "1" ? String(ui.view.n) : `${ui.view.device}.${ui.view.n}`);
  if (ui.tab === "flow") {
    if (ui.flowView !== "readable") params.set("file", ui.flowView);
    if (ui.flowDevice !== "1") params.set("path", ui.flowDevice);
  }
  const hash = params.toString();
  const url = `${location.pathname}${location.search}${hash ? `#${hash}` : ""}`;
  if (url === `${location.pathname}${location.search}${location.hash}`) return;
  history[push ? "pushState" : "replaceState"](null, "", url);
}

readHash();
window.addEventListener("popstate", () => {
  readHash();
  render();
});
window.addEventListener("hashchange", () => {
  readHash();
  render();
});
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

const topbar = el("header", "topbar");
const stoppedNote = el("div", "stopped-note");
stoppedNote.hidden = true;
const summaryBox = el("section", "summary");
const notices = el("section", "notices");
const nav = el("nav", "flow-runs");
nav.setAttribute("aria-label", "Flow runs");
const detail = el("section", "detail");
const root = document.getElementById("run");
root.append(stoppedNote, summaryBox, notices, el("div", "layout", nav, detail));
document.body.prepend(topbar);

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

/** The time now on the run's clock: while the run goes, the wall clock, so
 * a step's time counts up between events. */
function clock() {
  const live = connected && !model.suite.finished;
  return live ? Math.max(model.latestAt ?? 0, Date.now()) : model.latestAt;
}

setInterval(() => {
  if (connected && [...model.lanes.values()].some((l) => l.status === "running")) schedule();
}, 1000);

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

/** Give a URL's run-less step and block to the run the page shows, once
 * there is one. */
function placeUnplaced() {
  if (!unplaced.length && unplacedBlock === null) return;
  const entry = selected(entries());
  if (!entry) return;
  ui.selected = entry.key;
  for (const [device, step, after] of unplaced) scrubTo(`${entry.key}|${device}`, step, after);
  if (unplacedBlock !== null) ui.focus = `${entry.key}|${unplacedBlock}`;
  unplaced = [];
  unplacedBlock = null;
  writeHash();
}

function render() {
  placeUnplaced();
  renderTopbar();
  renderSummary();
  renderNotices();
  renderNav();
  renderDetail();
  syncViewer();
  if (focusPending) scrollToFocus();
  else if (scrollPending) scrollToChosenStep();
}

/** Bring `ui.focus` into view once its block is on the page. */
function scrollToFocus() {
  const target = [...detail.querySelectorAll("[data-block]")].find(
    (node) => node.dataset.block === ui.focus,
  );
  if (!target) return;
  focusPending = false;
  scrollPending = false;
  const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
  target.scrollIntoView({ block: "start", behavior: focusSmooth && !still ? "smooth" : "auto" });
  focusSmooth = false;
}

/** The block's key for `data-block` and `ui.focus`. */
function blockKey(lane, at) {
  return `${laneId(lane)}|${at + 1}`;
}

const TAB_NAMES = { steps: "Steps", flow: "Flow", recording: "Recording", a11y: "Accessibility" };

/** Buttons to the same block in the other tabs that show it. */
function blockLinks(lane, at, here) {
  const block = lane.blocks[at];
  if (!block) return "";
  const has = {
    steps: [...lane.steps.values()].some((s) => s.blockAt === at),
    recording: Boolean(block.recording),
    a11y: block.audits.length > 0,
  };
  const links = el("span", "block-links");
  for (const tab of ["steps", "recording", "a11y"]) {
    if (tab === here || !has[tab]) continue;
    const issues = block.audits.reduce((n, a) => n + a.issues.length, 0);
    const label = `${TAB_NAMES[tab]} of block ${block.name}${tab === "a11y" ? `: ${plural(issues, "issue")}` : ""}`;
    const button = el("button", `icon-link to-${tab}`, icon(tab), tab === "a11y" ? el("span", "small", String(issues)) : "");
    button.title = label;
    button.setAttribute("aria-label", label);
    button.addEventListener("click", () => {
      ui.tab = tab;
      ui.focus = blockKey(lane, at);
      focusPending = true;
      focusSmooth = true;
      writeHash();
      render();
    });
    links.append(button);
  }
  return links.childNodes.length ? links : "";
}

// Stroke icons, drawn inline: the page loads nothing it does not serve.
const ICONS = {
  steps: ["M9 6h11", "M9 12h11", "M9 18h11", "M4 6h1", "M4 12h1", "M4 18h1"],
  recording: ["M4 6h11v12H4z", "M15 10l5-3v10l-5-3"],
  a11y: ["M12 4.5a1 1 0 1 0 0 .01", "M5 8.5l7 1.5 7-1.5", "M12 10v4", "M9 21l3-7 3 7"],
  prev: ["M15 5l-7 7 7 7"],
  next: ["M9 5l7 7-7 7"],
  close: ["M6 6l12 12", "M18 6L6 18"],
};

const SVG = "http://www.w3.org/2000/svg";

function icon(name) {
  const ns = SVG;
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  for (const d of ICONS[name]) {
    const path = document.createElementNS(ns, "path");
    path.setAttribute("d", d);
    svg.append(path);
  }
  return svg;
}

function mark(tag, className, attrs) {
  const node = document.createElementNS(SVG, tag);
  if (className) node.setAttribute("class", className);
  for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, typeof v === "number" ? v.toFixed(1) : v);
  return node;
}

/** An arrow along `points`, its head on the last. */
function arrow(points, u, className) {
  const g = mark("g", className, {});
  g.append(mark("polyline", null, { points: points.map((p) => `${p.x},${p.y}`).join(" ") }));
  const [a, b] = points.slice(-2);
  const angle = Math.atan2(b.y - a.y, b.x - a.x);
  const head = [0, -0.45, 0.45].map((turn, i) => {
    const r = i === 0 ? 0 : 3.2 * u;
    return `${(b.x - r * Math.cos(angle + turn)).toFixed(1)},${(b.y - r * Math.sin(angle + turn)).toFixed(1)}`;
  });
  g.append(mark("polygon", null, { points: head.join(" ") }));
  return g;
}

/** Draw `shapes` (from `overlay`) over a screenshot of `screen`, in the
 * device's own coordinates, which the SVG scales as the image does. */
function drawMarks(svg, shapes, screen) {
  svg.replaceChildren();
  svg.hidden = !shapes.length;
  if (svg.hidden) return;
  svg.setAttribute("viewBox", `${screen.x} ${screen.y} ${screen.width} ${screen.height}`);
  // A hundredth of the screen's width: marks keep their size on any device.
  const u = screen.width / 100;
  for (const s of shapes) {
    if (s.shape === "match" || s.shape === "other") {
      const { x, y, width, height } = s.rect;
      svg.append(mark("rect", s.shape, { x, y, width, height, rx: u }));
    } else if (s.shape === "touch") {
      const { x, y } = s.at;
      svg.append(
        mark("circle", "touch", { cx: x, cy: y, r: 2.2 * u }),
        mark("line", "touch", { x1: x - 4 * u, y1: y, x2: x + 4 * u, y2: y }),
        mark("line", "touch", { x1: x, y1: y - 4 * u, x2: x, y2: y + 4 * u }),
      );
    } else if (s.shape === "path" && s.points.length > 1) {
      svg.append(arrow(s.points, u, `arrow${s.faded ? " faded" : ""}`));
      if (s.label) {
        const end = s.points.at(-1);
        const label = mark("text", "label", { x: end.x + 2 * u, y: end.y, "font-size": 4 * u });
        label.textContent = s.label;
        svg.append(label);
      }
    } else if (s.shape === "pinch") {
      // Two fingers on a diagonal through the centre: apart for a zoom in,
      // together for a zoom out.
      const c = s.center;
      const near = 8 * u;
      const far = near * Math.min(Math.max(s.scale, 0.25), 3);
      for (const k of [-1, 1]) {
        const at = (d) => ({ x: c.x + (k * d) / Math.SQRT2, y: c.y - (k * d) / Math.SQRT2 });
        svg.append(arrow([at(near), at(far)], u, "arrow"));
      }
      svg.append(mark("circle", "touch", { cx: c.x, cy: c.y, r: 1.2 * u }));
    }
  }
}

/** Once, after a load that names a step: bring it into view as soon as its
 * row is on the page, which in a long log is some events in. */
function scrollToChosenStep() {
  const chosen = [...ui.scrub.values()][0];
  const row = [...detail.querySelectorAll(".step-row.on")].find(
    (r) => r.querySelector(".n")?.textContent === String(chosen),
  );
  if (!row) return;
  scrollPending = false;
  row.scrollIntoView({ block: "center" });
}

const MARK = { running: "●", passed: "✓", failed: "✗" };

// The words the CLI prints, so the page and a terminal read alike. A word
// the CLI has none for is no longer than the CLI's own, and every chip in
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
const OVERALL_WORDS = { running: "RUNNING", passed: "PASSED", failed: "FAILED" };

function chip(kind, words, status) {
  return el("span", `chip ${kind} ${status}`, words[status] ?? status);
}

/** A failure code as the CLI prints it (`EF404`): an error's, or with
 * `warning` a warning's. A code the page has no fragment for shows as
 * events name it. */
function codeText(code, warning = false) {
  const fragment = codes[code];
  return fragment ? `${warning ? "W" : "E"}${fragment}` : String(code);
}

// ---- top bar -------------------------------------------------------------

function renderTopbar() {
  const finished = model.suite.finished;
  const [state, words] = stopped
    ? ["stopped", "Stopped · not served"]
    : finished
      ? ["finished", "Finished"]
      : connected
        ? ["live", "Live"]
        : ["reconnecting", "Reconnecting…"];
  connection.className = `connection ${state}`;
  connectionWords.textContent = words;
  if (runId && !idNode) topbar.insertBefore(idButton(), brand.nextSibling);
  stoppedNote.hidden = !stopped;
  stoppedNote.textContent = `This run is no longer served, so the page no longer updates and images not yet shown won't load. Run \`golem serve ${shortId ?? ""}\` and reload to see it again.`;
}

// The top bar is built once: every response is `no-store`, so an image made
// again is fetched again.
const logo = el("img", "logo");
logo.src = "assets/favicon.png";
// Decorative: the word beside it names it.
logo.alt = "";
const brand = el("span", "brand", logo, el("strong", null, "golem"), el("span", "faint", "/"), "run");
const connectionWords = el("span");
const connection = el("span", "connection", el("span", "dot"), connectionWords);
topbar.append(brand, el("span", "spacer"), connection);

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

// ---- summary -------------------------------------------------------------

function renderSummary() {
  const name = title(model);
  const overall = overallStatus(model);
  document.title = `${MARK[overall]} ${name} — golem`;
  const finished = model.suite.finished;
  const all = [...model.runs.values()];
  const targets = [...new Set(all.map((r) => r.target).filter(Boolean))];
  const meta = [];
  if (model.startedAt !== null) meta.push(`Started ${startTime(model.startedAt)}`);
  if (finished) meta.push(`took ${duration(finished.durationMs)}`);
  if (all.length) {
    meta.push(
      `${plural(all.length, "flow run")}${targets.length ? ` on ${targets.join(", ")}` : ""}`,
    );
  }
  const heading = el("div", "heading");
  heading.append(
    el("div", "title-row", el("h1", null, name), chip("overall", OVERALL_WORDS, overall)),
    el("div", "muted", meta.join(" · ")),
  );

  const tally = counts(model);
  const order = ["passed", "failed", "skipped", "running", "not run", "planned"];
  const bar = el("div", "bar");
  bar.setAttribute("role", "img");
  const legend = el("div", "legend");
  const said = [];
  for (const status of order) {
    const n = tally[status];
    if (!n) continue;
    const part = el("span", `part ${status}`);
    part.style.flexGrow = String(n);
    bar.append(part);
    legend.append(el("span", null, el("b", `count ${status}`, String(n)), ` ${status}`));
    said.push(`${n} ${status}`);
  }
  bar.setAttribute("aria-label", said.join(", "));
  const progress = el("div", "progress");
  progress.hidden = all.length === 0;
  progress.append(bar, legend);
  replace(summaryBox, heading, progress);
}

/** When the run started: the time alone today, else with the date. */
function startTime(ms) {
  const at = new Date(ms);
  const today = new Date().toDateString() === at.toDateString();
  return today
    ? `today ${at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}`
    : at.toLocaleString([], { dateStyle: "medium", timeStyle: "short" });
}

function renderNotices() {
  notices.hidden = model.notices.length === 0;
  if (model.notices.length === notices.dataset.count * 1) return;
  notices.dataset.count = model.notices.length;
  const items = model.notices.map((n) =>
    el("li", null, el("strong", null, n.kind), " ", n.text),
  );
  replace(notices, el("ul", null, ...items));
}

// ---- the list of flow runs -----------------------------------------------

const FILTERS = [
  ["all", "All", () => true],
  ["failed", "Failed", (s) => s === "failed"],
  ["passed", "Passed", (s) => s === "passed"],
  ["skipped", "Skipped", (s) => s === "skipped" || s === "not run"],
  ["running", "Running", (s) => s === "running"],
];

/** The flow runs the page lists, and a session's lanes as one more. */
function entries() {
  const list = [...model.runs.values()].map((run) => ({
    key: run.key,
    run,
    status: runStatus(model, run),
  }));
  const sessions = [...model.lanes.values()].filter((l) => l.run === null);
  if (sessions.length) {
    list.push({
      key: "session",
      run: null,
      lanes: sessions,
      status: sessions.some((l) => l.status === "failed") ? "failed" : "running",
    });
  }
  return list;
}

/** The entry shown: the reader's pick, else the first failed, else the
 * first running, else the first. */
function selected(list) {
  const picked = list.find((e) => e.key === ui.selected);
  return (
    picked ??
    list.find((e) => e.status === "failed") ??
    list.find((e) => e.status === "running") ??
    list[0] ??
    null
  );
}

function renderNav() {
  const list = entries();
  const shown = selected(list);
  const filters = el("div", "filters");
  for (const [key, label, test] of FILTERS) {
    const n = list.filter((e) => test(e.status)).length;
    if (key !== "all" && n === 0) continue;
    const button = el("button", `filter${ui.filter === key ? " on" : ""}`, label, el("span", "n", ` ${n}`));
    button.setAttribute("aria-pressed", String(ui.filter === key));
    button.addEventListener("click", () => {
      ui.filter = key;
      writeHash();
      render();
    });
    filters.append(button);
  }
  const test = (FILTERS.find(([k]) => k === ui.filter) ?? FILTERS[0])[2];
  const rows = el("div", "rows");
  for (const entry of list.filter((e) => test(e.status))) {
    const row = el(
      "button",
      `row${entry === shown ? " on" : ""}`,
      chip("flow", FLOW_WORDS, entry.status),
      el(
        "span",
        "row-text",
        el("span", "row-name", entryName(entry)),
        entry.run?.target ? el("span", "mono muted small", entry.run.target) : "",
        el("span", "muted small", entryDetail(entry)),
      ),
    );
    if (entry === shown) row.setAttribute("aria-current", "true");
    row.addEventListener("click", () => {
      ui.selected = entry.key;
      ui.focus = null;
      ui.view = null;
      ui.flowDevice = "1";
      ui.flowBlock = null;
      writeHash(true);
      render();
    });
    rows.append(row);
  }
  replace(nav, filters, rows, setup());
}

function entryName(entry) {
  if (!entry.run) return "Session";
  const run = entry.run;
  const number = typeof run.key === "number" ? `#${run.key} ` : "";
  return `${number}${run.name ?? run.flowName ?? ""}`;
}

function entryDetail(entry) {
  if (!entry.run) return plural(entry.lanes.length, "device");
  const run = entry.run;
  if (run.unrun) {
    const code = run.unrun.code ? `${codeText(run.unrun.code)} · ` : "";
    return `${code}${run.unrun.reason}`;
  }
  const lanes = run.lanes.map((k) => model.lanes.get(k));
  if (!lanes.length) return entry.status === "not run" ? "Did not run" : "Waiting";
  const steps = lanes.reduce((n, l) => n + l.steps.size, 0);
  const longest = Math.max(...lanes.map((l) => l.durationMs ?? 0));
  const parts = [];
  const f = failure(model, run);
  if (f?.code) parts.push(`${codeText(f.code)}${f.step ? ` at step ${f.step.index}` : ""}`);
  else parts.push(plural(steps, "step"));
  if (lanes.length > 1) parts.push(plural(lanes.length, "device"));
  if (longest) parts.push(duration(longest));
  return parts.join(" · ");
}

function setup() {
  const box = el("details", "setup");
  if (model.installs.some((i) => i.status === "failed" || i.status === "running")) box.open = true;
  box.hidden = model.installs.length === 0;
  const tally = {};
  for (const i of model.installs) tally[i.status] = (tally[i.status] ?? 0) + 1;
  const said = Object.entries(tally).map(([s, n]) => `${n} ${INSTALL_WORDS[s] ?? s}`);
  box.append(el("summary", null, `Setup · ${plural(model.installs.length, "install")}: ${said.join(", ")}`));
  model.installs.forEach((install, i) => box.append(installRow(install, String(i))));
  box.addEventListener("toggle", () => {
    setupOpen = box.open;
  });
  if (setupOpen !== null) box.open = setupOpen;
  return box;
}
// Whether the reader opened or closed the setup box; null = never touched.
let setupOpen = null;

function installRow(install, key) {
  const open = ui.openLogs.has(key);
  const row = el(
    "div",
    "install",
    el(
      "div",
      null,
      chip("install", INSTALL_WORDS, install.status),
      " ",
      el("span", "mono", install.app),
      ` on ${install.target}`,
      install.durationMs !== null ? el("span", "muted", ` ${duration(install.durationMs)}`) : "",
    ),
  );
  if (install.error) row.append(el("div", "muted small", install.error));
  if (install.lines.length) {
    const toggle = el("button", "link", `${open ? "Hide" : "Show"} output (${install.lines.length} lines)`);
    toggle.addEventListener("click", () => {
      if (ui.openLogs.has(key)) ui.openLogs.delete(key);
      else ui.openLogs.add(key);
      render();
    });
    row.append(toggle);
    // The output's DOM exists only while it is open: an iOS rebuild
    // writes thousands of lines.
    if (open) row.append(el("pre", "log", install.lines.join("\n")));
    else if (install.status === "failed") row.append(el("pre", "log", install.lines.slice(-20).join("\n")));
  }
  return row;
}

// ---- the flow run shown --------------------------------------------------

// The device cards and tab on the page, for the viewer to find its images.
let shown = { lanes: [], tab: "steps" };

function renderDetail() {
  const entry = selected(entries());
  if (!entry) {
    replace(detail, el("p", "muted", "Waiting for the run to start…"));
    return;
  }
  const lanes = entry.run ? entry.run.lanes.map((k) => model.lanes.get(k)) : entry.lanes;
  const head = el("div", "detail-head", el("h2", null, entryName(entry)), chip("flow", FLOW_WORDS, entry.status));
  if (entry.run?.path) head.append(el("span", "mono muted small", fileName(entry.run.path)));
  head.append(el("span", "spacer"));
  const rerun = rerunCommand(entry.run, lanes);
  if (rerun) head.append(copyButton("Copy re-run command", rerun));

  const parts = [head];
  if (entry.run?.unrun && entry.run.unrun.status !== "failed") {
    parts.push(el("div", "note", `Skipped: ${entry.run.unrun.reason}`));
  }
  const f = entry.run ? failure(model, entry.run) : null;
  if (f) parts.push(failureBox(f));

  if (!lanes.length && entry.status === "planned" && entry.run?.flowName) {
    // A flow that waits for a device: its chart, with nothing run yet.
    const repeat = entry.run.repeat === null ? null : { index: entry.run.repeat };
    const waiting = { key: "waiting", run: entry.run.key, device: "", status: "planned", steps: new Map(), blocks: [], frames: new Map(), repeat };
    const tabs = tabList([], entry.run);
    parts.push(tabs.node);
    shown = { lanes: [], tab: tabs.current };
    parts.push(
      tabs.current === "flow"
        ? flowCard(entry.run, [waiting])
        : el("p", "muted", "Waiting for a device. The Flow tab shows what will run."),
    );
  } else if (lanes.length) {
    const tabs = tabList(lanes);
    parts.push(tabs.node);
    shown = { lanes, tab: tabs.current };
    if (tabs.current === "flow") parts.push(flowCard(entry.run, lanes));
    else if (tabs.current === "recording") parts.push(...lanes.map(recordingCard));
    else if (tabs.current === "a11y") parts.push(...lanes.map(a11yCard));
    else parts.push(...lanes.map(laneCard));
  }
  replace(detail, ...parts);
}

function failureBox(f) {
  const where = [];
  if (f.step) where.push(`Step ${f.step.index}`, el("span", "mono", f.step.action), " in block ", el("span", "mono", f.step.block));
  if (f.lane) where.push(` on ${deviceName(f.lane.device)}`);
  const box = el(
    "div",
    "failure",
    f.code ? el("span", "chip code failed", codeText(f.code)) : "",
    el("div", "failure-text", el("strong", null, f.message ?? "Failed"), where.length ? el("span", "small", ...spaced(where)) : ""),
  );
  return box;
}

function spaced(parts) {
  const out = [];
  parts.forEach((p, i) => {
    out.push(p);
    if (i === 0 && parts.length > 1) out.push(" · ");
  });
  return out;
}

function tabList(lanes, run = model.runs.get(lanes[0]?.run)) {
  const recordings = lanes.reduce((n, l) => n + l.blocks.filter((b) => b.recording).length, 0);
  const issues = lanes.reduce((n, l) => n + l.a11yIssues, 0);
  const going = lanes.some((l) => l.status === "running");
  const tabs = [["steps", "Steps", 0]];
  if (run?.flowName) tabs.push(["flow", "Flow", 0]);
  if (recordings) tabs.push(["recording", "Recording", 0]);
  if (issues) tabs.push(["a11y", "Accessibility", issues]);
  const current = tabs.some(([k]) => k === ui.tab) ? ui.tab : "steps";
  const node = el("div", "tabs");
  node.setAttribute("role", "tablist");
  for (const [key, label, n] of tabs) {
    // A tab whose content grows as the run goes.
    const dot = going && (key === "recording" || key === "a11y") ? el("span", "live-dot") : "";
    if (dot) dot.title = "More comes as each block ends";
    const tab = el(
      "button",
      `tab${key === current ? " on" : ""}`,
      label,
      n ? el("span", "chip warning count", String(n)) : "",
      dot,
    );
    tab.setAttribute("role", "tab");
    tab.setAttribute("aria-selected", String(key === current));
    tab.addEventListener("click", () => {
      ui.tab = key;
      ui.focus = null;
      ui.flowBlock = null;
      ui.view = null;
      writeHash();
      render();
    });
    node.append(tab);
  }
  return { node, current };
}

/** `golem run` for this flow on the run's first platform with the seed it
 * ran with, so fake data comes out the same. */
function rerunCommand(run, lanes) {
  if (!run?.path) return null;
  const lane = lanes.find((l) => l.status === "failed" && l.seed !== null) ?? lanes.find((l) => l.seed !== null);
  if (!lane) return null;
  const platform = lane.device.split("/")[0];
  return `golem run ${shellWord(run.path)} --platform ${shellWord(platform)} --seed ${lane.seed}`;
}

function shellWord(word) {
  return /^[\w./=:@%+-]+$/.test(word) ? word : `'${word.replaceAll("'", "'\\''")}'`;
}

function copyButton(label, text) {
  const button = el("button", "button", label);
  button.title = text;
  button.addEventListener("click", async () => {
    button.textContent = (await copy(text)) ? "Copied" : text;
    setTimeout(() => {
      button.textContent = label;
    }, 1500);
  });
  return button;
}

// ---- flow ----------------------------------------------------------------

// Each flow's chart as the daemon gives it, by `<flow>|<repeat>`: `null`
// while it loads, `{missing: true}` for a run that kept no copy of its
// flow file.
const flowFiles = new Map();

function flowFile(run, lane) {
  const repeat = lane?.repeat?.index ?? null;
  const key = `${run.flowName}|${repeat}`;
  if (!flowFiles.has(key)) {
    flowFiles.set(key, null);
    fetch(`flow/${encodeURIComponent(run.flowName)}${repeat === null ? "" : `?repeat=${repeat}`}`)
      .then((r) => (r.ok ? r.json() : { missing: true }))
      .catch(() => ({ missing: true }))
      .then((file) => {
        flowFiles.set(key, file);
        schedule();
      });
  }
  return flowFiles.get(key);
}

// The flow card keeps its element, so the chart's scroll and the file's
// stay put as events arrive.
const flowCards = new Map();

function flowCard(run, lanes) {
  const device = Math.min(Math.max(Number(ui.flowDevice), 1), lanes.length);
  const lane = lanes[device - 1];
  const file = flowFile(run, lane);
  if (!file) return el("p", "muted", "Loading the flow…");
  if (file.missing && lanes.some((l) => l.status === "running")) {
    // Asked for before the run kept it, perhaps: ask again on a later render.
    flowFiles.delete(`${run.flowName}|${lane.repeat?.index ?? null}`);
    return el("p", "muted", "Loading the flow…");
  }
  if (file.missing) {
    return el("p", "note", "This run kept no copy of its flow file. Runs from this version of golem on keep one.");
  }
  const key = `${run.key}|${lane.repeat?.index ?? ""}`;
  let card = flowCards.get(key);
  if (!card) {
    card = createFlowCard(file);
    flowCards.set(key, card);
  }
  card.update(lanes, device);
  return card.root;
}

const FLOW_STATE_WORDS = {
  passed: "passed",
  failed: "failed",
  running: "running",
  skipped: "skipped: where misses",
};

function createFlowCard(file) {
  const chart = file.chart ?? null;
  const root = el("div", "flow");
  const picker = el("div", "flow-device muted small");

  const chartBody = el("div", "flowchart-body");
  if (chart) {
    const doc = new DOMParser().parseFromString(chart.svg, "image/svg+xml");
    chartBody.append(document.importNode(doc.documentElement, true));
    chartBody.addEventListener("click", (event) => {
      const node = event.target.closest?.("[data-block]");
      if (!node) return;
      ui.flowBlock = Number(node.dataset.block);
      render();
      root.querySelector(`.flow-block[data-block="${ui.flowBlock}"], .toml-line.picked`)?.scrollIntoView({ block: "nearest", behavior: "smooth" });
    });
  }
  const legend = el(
    "footer",
    "flow-legend muted small",
    ...[
      ["passed", "passed"],
      ["running", "running"],
      ["failed", "failed"],
      ["skipped", "skipped: where misses"],
      ["idle", "not run"],
    ].map(([cls, label]) => el("span", null, el("span", `swatch ${cls}`), label)),
  );
  const chartBox = el(
    "section",
    "flow-chart",
    el("header", "flow-box-head", el("strong", null, "Flowchart"), el("span", "spacer"), chart ? copyButton("Copy as Mermaid", chart.mermaid) : ""),
    chart ? chartBody : el("p", "note", `This flow file no longer parses: ${file.error}`),
    chart ? legend : "",
  );
  chartBox.setAttribute("aria-label", "Flowchart");

  const readableTab = el("button", "seg", "Readable");
  const tomlTab = el("button", "seg", "TOML");
  for (const [button, view] of [
    [readableTab, "readable"],
    [tomlTab, "toml"],
  ]) {
    button.setAttribute("role", "tab");
    button.addEventListener("click", () => {
      ui.flowView = view;
      writeHash();
      render();
    });
  }
  const segs = el("div", "segs", readableTab, tomlTab);
  segs.setAttribute("role", "tablist");
  segs.setAttribute("aria-label", "How to show the flow file");
  const fileBody = el("div", "flow-file-body");
  const fileBox = el(
    "section",
    "flow-file",
    el("header", "flow-box-head", segs, el("span", "spacer"), copyButton("Copy TOML", file.source)),
    fileBody,
  );
  fileBox.setAttribute("aria-label", "Flow file");

  const lines = file.source.split("\n");
  if (lines.at(-1) === "") lines.pop();
  const toml = el(
    "ol",
    "toml mono",
    ...lines.map((text) => el("li", "toml-line", el("span", "code", text || " "))),
  );
  const readable = chart ? el("div", "readable", ...chart.blocks.map((b) => readableBlock(chart, b))) : el("p", "muted", "Only the TOML shows while the file does not parse.");
  if (chart?.teardown.length) {
    readable.append(
      el(
        "section",
        "flow-block",
        el("div", "flow-block-head", el("strong", null, "Teardown"), el("span", "spacer"), el("span", "muted small", "after the flow, pass or fail")),
        stepList(chart.teardown),
      ),
    );
  }
  root.append(picker, el("div", "flow-panes", chartBox, fileBox));

  function update(lanes, device) {
    const lane = lanes[device - 1];
    if (lanes.length > 1) {
      const select = el("select");
      select.id = "flow-device";
      lanes.forEach((l, i) => {
        const option = el("option", null, `${deviceName(l.device)} · ${splitDevice(l.device)[0]}`);
        option.value = String(i + 1);
        option.selected = i + 1 === device;
        select.append(option);
      });
      select.addEventListener("change", () => {
        ui.flowDevice = select.value;
        writeHash();
        render();
      });
      const label = el("label", null, "Path shown for");
      label.htmlFor = "flow-device";
      replace(picker, label, select, el("span", null, "Each device can take its own path through the flow."));
    } else {
      replace(
        picker,
        lane.status === "planned"
          ? "Waiting for a device. The chart shows the flow; nothing has run yet."
          : `Path taken on ${deviceName(lane.device)}`,
      );
    }

    const path = chart ? flowPath(lane, chart) : { blocks: new Map(), edges: new Set() };
    const running = [...lane.steps.values()].reverse().find((s) => s.status === "running");
    const here = [...path.blocks].find(([, state]) => state === "running" || state === "failed")?.[0] ?? null;
    // The step picked on the Steps tab or the filmstrip, if any.
    const chosen = lane.steps.get(ui.scrub.get(laneId(lane)));
    const chosenBlock = chosen ? (lane.blocks[chosen.blockAt]?.index ?? null) : null;
    const picked = ui.flowBlock ?? chosenBlock ?? here;
    for (const node of chartBody.querySelectorAll("[data-block]")) {
      const i = Number(node.dataset.block);
      const state = path.blocks.get(i) ?? "idle";
      node.setAttribute("class", `node block ${state}${i === picked ? " picked" : ""}${i === chart.entry ? " entry" : ""}`);
      // A dash that travels round the running block's border.
      let sweep = node.querySelector("rect.sweep");
      if (state === "running" && !sweep) {
        const box = node.querySelector("rect");
        if (box) {
          sweep = box.cloneNode(false);
          sweep.setAttribute("class", "sweep");
          sweep.setAttribute("pathLength", "100");
          box.after(sweep);
        }
      } else if (state !== "running" && sweep) {
        sweep.remove();
      }
    }
    for (const node of chartBody.querySelectorAll("[data-edge]")) {
      node.classList.toggle("taken", path.edges.has(Number(node.dataset.edge)));
    }
    for (const node of readable.querySelectorAll(".flow-block[data-block]")) {
      const i = Number(node.dataset.block);
      const state = path.blocks.get(i) ?? "idle";
      node.className = `flow-block ${state}${i === picked ? " picked" : ""}`;
      node.querySelector(".state").textContent = FLOW_STATE_WORDS[state] ?? "not run";
      node.querySelectorAll("li").forEach((li, n) => {
        li.classList.toggle("now", state === "running" && running?.inBlock === n);
        li.classList.toggle("chosen", i === chosenBlock && chosen?.inBlock === n);
      });
    }
    const span = chart?.blocks[picked]?.lines ?? null;
    [...toml.children].forEach((li, n) => {
      li.classList.toggle("picked", span !== null && n + 1 >= span[0] && n + 1 <= span[1]);
    });

    const view = ui.flowView === "toml" || !chart ? "toml" : "readable";
    readableTab.setAttribute("aria-selected", String(view === "readable"));
    tomlTab.setAttribute("aria-selected", String(view === "toml"));
    const shown = view === "toml" ? toml : readable;
    if (fileBody.firstChild !== shown) replace(fileBody, shown);
  }
  return { root, update };
}

function readableBlock(chart, b) {
  const notes = [];
  if (b.for_each) notes.push(`Once for each row of [[data]] (${plural(chart.data_rows, "row")})`);
  if (b.where) notes.push(["Only where ", el("span", "mono", b.where)]);
  if (b.run_flow) notes.push(["Runs the flow ", el("span", "mono", b.run_flow)]);
  if (b.max_iterations !== null) notes.push(`At most ${plural(b.max_iterations, "time")}`);
  const then = [];
  if (b.branch.length) {
    const arms = b.branch.map((a) =>
      a.condition === null ? ["otherwise go to ", el("span", "mono", a.goto)] : ["if ", el("span", "mono", a.condition), ", go to ", el("span", "mono", a.goto)],
    );
    if (b.next && !b.branch.some((a) => a.condition === null)) arms.push(["otherwise go to ", el("span", "mono", b.next)]);
    then.push("Then: ", ...arms.flatMap((arm, i) => [i ? "; " : "", ...arm]), ".");
  } else if (b.next) {
    then.push("Then go to ", el("span", "mono", b.next), ".");
  }
  const section = el(
    "section",
    "flow-block",
    el("div", "flow-block-head", el("span", "mono muted small", String(b.index + 1)), el("strong", "mono", b.name), el("span", "spacer"), el("span", "state small")),
    ...notes.map((n) => el("div", "muted small", ...[n].flat())),
    stepList(b.steps),
    then.length ? el("div", "muted small", ...then) : "",
  );
  section.dataset.block = String(b.index);
  return section;
}

function stepList(steps) {
  if (!steps.length) return el("p", "muted small", "No steps.");
  return el(
    "ol",
    "flow-steps",
    ...steps.map((s) => el("li", null, el("span", "mono", s.action), s.target ? " " : "", s.target ? el("span", "mono muted", s.target) : "")),
  );
}

// ---- lanes ---------------------------------------------------------------

// Lane cards keep their element between renders, so a filmstrip scrolled
// or a frame picked stays put as events arrive.
const laneCards = new Map();

function laneCard(lane) {
  let card = laneCards.get(lane.key);
  if (!card) {
    card = createLaneCard(lane);
    laneCards.set(lane.key, card);
  }
  card.update(lane);
  return card.root;
}

function laneHead(lane) {
  const [platform, name] = splitDevice(lane.device);
  const facts = [plural(lane.steps.size, "step")];
  if (lane.durationMs !== null) facts.push(duration(lane.durationMs));
  if (lane.repeat !== null) facts.push(`repeat ${lane.repeat}`);
  return el(
    "header",
    "lane-head",
    chip("flow", FLOW_WORDS, lane.status),
    el("strong", null, name),
    el("span", "mono muted small", platform),
    lane.code ? el("span", "chip code failed", codeText(lane.code)) : "",
    el("span", "spacer"),
    el("span", "muted small", facts.join(" · ")),
  );
}

function createLaneCard(lane) {
  const root = el("article", "lane");
  const head = el("header");
  const shot = el("img", "shot");
  shot.alt = "";
  const placeholder = el("div", "shot placeholder");
  const marks = document.createElementNS(SVG, "svg");
  marks.setAttribute("class", "marks");
  marks.setAttribute("aria-hidden", "true");
  const opener = el("button", "screen-open", shot, marks);
  opener.title = "Open in the viewer";
  // The screen shown, numbered as the strip numbers it, for the viewer to
  // open at.
  let shownKey = null;
  opener.addEventListener("click", () => {
    const at = shownKey ?? screens(current).at(-1)?.at;
    if (at === undefined) return;
    openViewer(laneId(current), at);
  });
  const screen = el("div", "screen", opener, placeholder);
  const caption = el("span", "caption-text");
  const position = el("span", "mono");
  const marksOn = el("input");
  marksOn.type = "checkbox";
  marksOn.addEventListener("change", () => {
    ui.overlay = marksOn.checked;
    writeHash();
    render();
  });
  const marksToggle = el("label", "marks-toggle", marksOn, "Overlay");
  marksToggle.title = "Draw what the step matched, where it touched and the way it swiped";
  const follow = el("button", "link small", "Follow live");
  follow.title = "Show each new screen as the run goes";
  // Every control keeps its place, shown or not, so none moves as the
  // screen changes.
  const captionRow = el(
    "div",
    "caption muted small",
    caption,
    el("span", "caption-controls", position, el("span", "spacer"), marksToggle),
  );
  const strip = el("div", "filmstrip");
  strip.setAttribute("aria-label", "The screen each step acted on; arrow keys step through them");
  strip.addEventListener("keydown", (event) => {
    const step = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
    if (!step) return;
    const list = screens(current);
    const at = [...strip.children].findIndex((t) => t.classList.contains("on"));
    const next = list[Math.min(Math.max(at + step, 0), list.length - 1)];
    if (!next) return;
    event.preventDefault();
    selectStep(next.at);
    thumbs.get(next.at)?.focus({ preventScroll: true });
  });
  const steps = el("div", "steps");
  // A fade marks a side the strip can still scroll to.
  const edges = () => {
    const end = strip.scrollWidth - strip.clientWidth;
    strip.classList.toggle("more-left", strip.scrollLeft > 1);
    strip.classList.toggle("more-right", strip.scrollLeft < end - 1);
  };
  strip.addEventListener("scroll", edges, { passive: true });
  // Centre the frame shown in the strip, scrolling it alone, not the page.
  // A strip not yet laid out has no width: its first size centres it.
  let stripAt = -1;
  const centre = (smooth) => {
    const thumb = strip.children[stripAt];
    if (!thumb || strip.clientWidth === 0) return;
    const left = thumb.offsetLeft - strip.offsetLeft - (strip.clientWidth - thumb.offsetWidth) / 2;
    const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
    strip.scrollTo({ left, behavior: smooth && !still ? "smooth" : "auto" });
  };
  new ResizeObserver(() => {
    centre(false);
    edges();
  }).observe(strip);
  // The place of the frame the running step will leave.
  const waiting = el("span", "thumb waiting", el("span", "thumb-wait", "…"), el("span", "mono"));
  waiting.setAttribute("aria-hidden", "true");
  const film = el("div", "film", strip);
  root.append(head, el("div", "lane-body", el("div", "screen-col", screen, captionRow), steps), film);

  let current = lane;
  const thumbs = new Map();
  follow.addEventListener("click", () => {
    ui.scrub.delete(laneId(current));
    ui.after.delete(laneId(current));
    writeHash();
    update(current);
  });

  // A step, from the list or the strip, shows the screen it acted on, if
  // there is one, else the screen after it.
  function selectStep(n) {
    const before = screenFor(current, n) !== null;
    if (!before && !current.frames.has(n)) return;
    if (ui.selected === null) ui.selected = entryKeyOf(current);
    scrubTo(laneId(current), n, !before);
    writeHash();
    update(current);
  }

  function update(next) {
    current = next;
    const head = laneHead(next);
    root.firstChild.replaceWith(head);

    const list = screens(next);
    const id = laneId(next);
    const chosen = ui.scrub.get(id);
    // Following the newest screen, unless a failure's screenshot is newer.
    const latest = latestScreenshot(next);
    const following = chosen === undefined;
    const newest = list.at(-1) ?? null;
    // As the run goes, the running step, on the newest screen.
    const running = next.status === "running" ? [...next.steps.values()].findLast((s) => s.status === "running") : null;
    const n = following
      ? latest === newest?.frame.screenshot
        ? Math.max(newest.at, running?.index ?? 0)
        : null
      : chosen;
    const after = !following && ui.after.has(id) ? (next.frames.get(n) ?? null) : null;
    const before = n === null || after ? null : screenFor(next, n);
    const frame = after ?? before?.frame ?? null;
    const path = frame ? frame.screenshot : following ? latest : null;
    if (path) {
      const src = fileUrl(path);
      if (shot.getAttribute("src") !== src) shot.src = src;
    }
    opener.hidden = !path;
    placeholder.hidden = Boolean(path);
    placeholder.textContent =
      next.status === "running" ? "No screenshot yet" : "No screenshots: run with --trace for one after each step";

    const index = frame ? list.findIndex((s) => s.frame === frame) : -1;
    shownKey = index >= 0 ? list[index].at : null;
    const atFailure = !frame && Boolean(path) && path === next.evidence;
    const status = (k) => STEP_WORDS[next.steps.get(k)?.status] ?? "";
    const older = before && !before.exact;
    let text = "";
    if (after) text = `After step ${n} · ${status(n)}`;
    else if (before && next.steps.has(n)) text = `Before step ${n} · ${status(n)}`;
    else if (before) text = next.status === "running" ? `Before step ${n}` : "End";
    else if (atFailure) text = "At the failure";
    const tag = older ? el("span", "tag older", "older screen") : "";
    if (older) {
      const k = before.frame.afterStep;
      tag.title = `No screenshot right before step ${n}: this is the screen ${k === 0 ? "at start" : `after step ${k}`}`;
    }
    replace(caption, text, tag);
    position.textContent = index >= 0 && list.length > 1 ? `${index + 1} / ${list.length}` : "";
    shot.alt = `${deviceName(next.device)}: ${text || "latest screen"}`;
    // Picking a screen stops following the run; this goes back to it.
    if (!following && next.status === "running") head.append(follow);

    // What a step did belongs on the screen it acted on, or the screenshot
    // its failure took. On an older screen it may have moved: drawn faint.
    const acting = before
      ? next.steps.get(n)
      : atFailure
        ? [...next.steps.values()].find((s) => s.screenshot === path)
        : null;
    const shapes = acting ? overlay(acting) : [];
    const screenSize = before ? before.frame.screen : atFailure ? next.screen : null;
    const drawable = shapes.length > 0 && Boolean(screenSize);
    marksOn.checked = ui.overlay;
    marks.classList.toggle("older", Boolean(older));
    drawMarks(marks, drawable && ui.overlay ? shapes : [], screenSize);

    const going = next.status === "running";
    film.hidden = list.length < (going ? 1 : 2);
    const seen = new Set();
    list.forEach((sc, i) => {
      seen.add(sc.at);
      let thumb = thumbs.get(sc.at);
      if (!thumb) {
        const img = el("img");
        img.alt = "";
        img.loading = "lazy";
        thumb = el("button", "thumb", img, el("span", "mono", ""));
        thumb.addEventListener("click", () => selectStep(sc.at));
        thumbs.set(sc.at, thumb);
      }
      const src = fileUrl(sc.frame.screenshot);
      const img = thumb.firstChild;
      if (img.getAttribute("src") !== src) img.src = src;
      thumb.lastChild.textContent = sc.end ? "end" : String(sc.at);
      const status = next.steps.get(sc.at)?.status ?? "end";
      thumb.className = `thumb ${status}${i === index ? " on" : ""}`;
      thumb.setAttribute("aria-label", sc.end ? "Screen at the end" : `Screen step ${sc.at} acted on`);
      thumb.setAttribute("aria-current", String(i === index));
      if (strip.children[i] !== thumb) strip.insertBefore(thumb, strip.children[i] ?? null);
    });
    // A session between steps waits on its caller, not on a screen.
    if (going && (next.run !== null || running)) {
      waiting.lastChild.textContent = String((newest?.at ?? 0) + 1);
      if (strip.lastChild !== waiting) strip.append(waiting);
    } else {
      waiting.remove();
    }
    if (index !== stripAt) {
      const first = stripAt < 0;
      stripAt = index;
      centre(!first);
    }
    edges();
    for (const [key, thumb] of thumbs) {
      if (!seen.has(key)) {
        thumb.remove();
        thumbs.delete(key);
      }
    }

    renderSteps(steps, next, frame && next.steps.has(n) ? n : null, selectStep);
  }

  return { root, update };
}

function renderSteps(box, lane, shown, select) {
  const all = [...lane.steps.values()];
  const groups = [];
  for (const step of all) {
    const last = groups.at(-1);
    if (last && last.at === step.blockAt) last.steps.push(step);
    else groups.push({ at: step.blockAt, steps: [step] });
  }
  const now = clock();
  const nodes = [];
  if (groups.length) {
    nodes.push(el("div", "timeline-key muted", "Bars: each block within the flow, each step within its block"));
  }
  for (const group of groups) {
    const block = lane.blocks[group.at];
    const facts = block ? iteration(lane, block) : "";
    const took = block ? elapsed(block.startedAt, block.endedAt, now) : null;
    const head = el(
      "div",
      "block-head",
      el("span", "block-name mono", block?.name ?? group.steps[0].block),
      el("span", null, facts),
      blockLinks(lane, group.at, "steps"),
      el("span", "rule"),
        timeline(
          block && span(block.startedAt, block.endedAt, lane.startedAt, lane.endedAt, now),
          "block",
          block && `Block: ${when(block.startedAt, block.endedAt, lane.startedAt, now)} of the flow's ${duration(elapsed(lane.startedAt, lane.endedAt, now))}`,
        ),
      el("span", "time mono small", seconds(took)),
    );
    head.dataset.block = blockKey(lane, group.at);
    nodes.push(head);
    for (const step of group.steps) nodes.push(stepRow(step, lane, block, now, shown, select));
  }
  if (lane.status === "running") nodes.push(...liveRows(lane, now));
  if (lane.reason) nodes.push(el("div", "message failed", lane.reason));
  replace(box, ...nodes);
}

/** While a lane goes: a line for what it does now, then the steps of the
 * running block still to run, from the flow file. */
function liveRows(lane, now) {
  const rows = [];
  const all = [...lane.steps.values()];
  const running = all.findLast((s) => s.status === "running");
  const line = (text, idle) =>
    el("div", "step", el("span"), el("div", "step-row", el("span", `now-line${idle ? " idle" : ""}`, el("span"), text)));
  if (running) {
    const what = [running.action, running.selector].filter(Boolean).join(" ");
    rows.push(line(`running step ${running.index} · ${what} · ${ticking(elapsed(running.startedAt, null, now))}`));
  } else if (lane.run === null) {
    const since = all.at(-1)?.endedAt ?? lane.startedAt;
    rows.push(line(`waiting for the next step · ${ticking(elapsed(since, null, now))}`, true));
  }
  const run = lane.run === null ? null : model.runs.get(lane.run);
  const file = run?.flowName ? flowFile(run, lane) : null;
  const last = lane.steps.get(lane.lastStep);
  pendingSteps(lane, file?.chart).forEach((s, i) => {
    rows.push(
      el(
        "div",
        "step pending",
        el("span"),
        el(
          "div",
          "step-row",
          el(
            "span",
            "step-line",
            el("span", "n mono", String(last.index + i + 1)),
            el("span", "chip step"),
            el("span", "what", el("strong", null, s.action), s.target ? el("span", "mono muted small", ` ${s.target}`) : ""),
            el("span", "track"),
            el("span", "time mono muted small", "not run"),
          ),
        ),
      ),
    );
  });
  return rows;
}

/** A bar placed where `where` (from `span`) says, or an empty track. */
function timeline(where, kind, label) {
  const fill = el("span", `fill ${kind}`);
  if (where) {
    fill.style.left = `${(where.offset * 100).toFixed(2)}%`;
    fill.style.width = `${(where.width * 100).toFixed(2)}%`;
  } else {
    fill.hidden = true;
  }
  const track = el("span", "track", fill);
  if (label) track.title = label;
  return track;
}

/** `[start, end]` as offsets from `from`: "2.6 s to 5.2 s". */
function when(start, end, from, now) {
  if (start === null || from === null) return "";
  const s = (ms) => `${(ms / 1000).toFixed(1)} s`;
  return `${s(start - from)} to ${s((end ?? now) - from)}`;
}

function elapsed(start, end, now) {
  const stop = end ?? now;
  return start === null || stop === null ? null : Math.max(0, Math.round(stop - start));
}

function stepRow(step, lane, block, now, shown, select) {
  const hasFrame = lane.frames.has(step.index) || screenFor(lane, step.index) !== null;
  const row = el(hasFrame ? "button" : "div", `step-row${step.index === shown ? " on" : ""}`);
  const bar = timeline(
    block && span(step.startedAt, step.endedAt, block.startedAt, block.endedAt, now),
    step.status,
    block && `${when(step.startedAt, step.endedAt, block.startedAt, now)} of the block's ${duration(elapsed(block.startedAt, block.endedAt, now))}`,
  );
  row.append(
    el(
      "span",
      "step-line",
      el("span", "n mono", String(step.index)),
      chip("step", STEP_WORDS, step.status),
      el(
        "span",
        "what",
        el("strong", null, step.action),
        step.selector ? el("span", "mono muted small", ` ${step.selector}`) : "",
        ...stepTags(step).map((t) => el("span", `tag ${t.tone}`, t.text)),
      ),
      bar,
      el(
        "span",
        "time mono muted small",
        step.status === "running" ? `${ticking(elapsed(step.startedAt, null, now))}…` : seconds(step.durationMs),
      ),
    ),
  );
  if (step.status === "running") {
    // How long a step will take is not known: the bar moves, not fills.
    const fill = bar.firstChild;
    fill.hidden = false;
    fill.removeAttribute("style");
    fill.classList.add("indeterminate");
  }
  if (step.message) {
    const code = step.code ? el("span", "mono", `${codeText(step.code, step.status === "warning")} `) : "";
    row.append(el("span", `message ${step.status}`, code, step.message));
  }
  if (hasFrame) row.addEventListener("click", () => select(step.index));

  const item = el("div", "step", el("span"), row);
  const subs = step.substeps;
  if (!subs.length && !step.treeStats) return item;
  const key = `${laneId(lane)}|${step.index}`;
  const open = ui.openSteps.get(key) ?? step.status === "failed";
  const toggle = el("button", `disclose${open ? " open" : ""}`, icon("next"));
  const what = subs.length ? plural(subs.length, "substep") : "tree stats";
  const label = `${open ? "Hide" : "Show"} the ${what} of step ${step.index}`;
  toggle.title = label;
  toggle.setAttribute("aria-label", label);
  toggle.setAttribute("aria-expanded", String(open));
  toggle.addEventListener("click", () => {
    ui.openSteps.set(key, !open);
    render();
  });
  item.firstChild.replaceWith(toggle);
  if (!open) return item;
  // Each substep on the step's own scale, which a settle reported after
  // the step ended stretches. An instant is a tick; one with a duration is
  // a bar that ends when it was reported.
  const from = step.startedAt;
  const to = Math.max(step.endedAt ?? now ?? 0, ...subs.map((x) => x.at ?? 0));
  const list = el(
    "ol",
    "substeps mono small",
    ...subs.map((sub) => {
      const { text, tone } = substepText(sub);
      const lasted = sub.duration_ms ?? 0;
      const where = sub.at === null ? null : span(sub.at - lasted, sub.at, from, to, now);
      const s = (ms) => `${(Math.max(0, ms) / 1000).toFixed(3)} s`;
      const label =
        sub.at === null || from === null
          ? ""
          : lasted
            ? `${s(sub.at - lasted - from)} to ${s(sub.at - from)} into the step`
            : `At ${s(sub.at - from)} into the step`;
      return el(
        "li",
        tone ?? null,
        el("span", "text", text),
        timeline(where, `sub${lasted ? "" : " instant"}`, label),
        el("span", "time"),
      );
    }),
  );
  if (step.treeStats) {
    const t = step.treeStats;
    const nodes = t.min_nodes === t.max_nodes ? t.max_nodes : `${t.min_nodes}~${t.max_nodes}`;
    list.append(el("li", "muted", el("span", "text", `{${t.fetches} trees, ${nodes} nodes}`)));
  }
  item.append(list);
  return item;
}

// Videos keep their element, so one playing isn't reset by the next event.
const videos = new Map();

function recordingCard(lane) {
  const items = lane.blocks
    .map((b, at) => [b, at])
    .filter(([b]) => b.recording)
    .map(([b, at]) => {
      let video = videos.get(b.recording);
      if (!video) {
        video = el("video");
        video.controls = true;
        video.preload = "metadata";
        video.src = fileUrl(b.recording);
        video.setAttribute("aria-label", `Recording of block ${b.name} on ${deviceName(lane.device)}`);
        videos.set(b.recording, video);
      }
      const label = iteration(lane, b) ? `${b.name} · ${iteration(lane, b)}` : b.name;
      const figure = el(
        "figure",
        "recording",
        video,
        el("figcaption", "small", el("span", "mono", label), blockLinks(lane, at, "recording")),
      );
      figure.dataset.block = blockKey(lane, at);
      return figure;
    });
  const block = runningBlock(lane);
  if (block && items.length) {
    items.push(
      el(
        "figure",
        "recording",
        el("div", "video-wait", el("span", "rec-dot"), `recording ${block.name}…`, el("br"), el("span", "small muted", "the video appears when the block ends")),
        el("figcaption", "small", el("span", "mono", block.name)),
      ),
    );
  }
  return el(
    "article",
    "lane",
    laneHead(lane),
    items.length
      ? el("div", "recordings", ...items)
      : el("p", "muted pad", block ? "No recordings yet: a block's video appears when it ends" : "No recordings for this device"),
  );
}

/** The block a running lane is in, if any. */
function runningBlock(lane) {
  const block = lane.status === "running" ? lane.blocks.at(-1) : null;
  return block && block.endedAt === null ? block : null;
}

// Marked screenshots keep their element, so a render doesn't fetch them again.
const marked = new Map();

function a11yCard(lane) {
  const groups = lane.blocks
    .flatMap((b, at) => b.audits.map((audit) => [b, audit, at]))
    .map(([b, audit, at]) => {
      const facts = iteration(lane, b);
      // Numbered as the marked screenshot numbers them.
      const issues = el(
        "ul",
        null,
        ...audit.issues.map((i) => {
          const status = i.severity === "error" ? "failed" : "warning";
          return el(
            "li",
            null,
            el("span", `mark ${status}`, String(i.number)),
            chip("step", STEP_WORDS, status),
            el("span", null, i.message),
          );
        }),
      );
      const body = el("div", "a11y-body");
      if (audit.screenshot) {
        let button = marked.get(audit.screenshot);
        if (!button) {
          const img = el("img", "shot");
          img.alt = `Accessibility issues marked on the screen after block ${b.name}`;
          img.loading = "lazy";
          img.src = fileUrl(audit.screenshot);
          button = el("button", "screen a11y-shot", img);
          button.title = "Open in the viewer";
          marked.set(audit.screenshot, button);
        }
        const n = a11yItems(lane).findIndex((item) => item.src === fileUrl(audit.screenshot)) + 1;
        button.onclick = () => openViewer(laneId(lane), n);
        body.append(button);
      } else {
        body.append(el("p", "muted small a11y-none", "No marked screenshot: this audit checked the UI tree only"));
      }
      body.append(issues);
      const group = el(
        "div",
        "a11y",
        el(
          "div",
          "block-head",
          el("span", "block-name mono", b.name),
          el("span", null, facts),
          blockLinks(lane, at, "a11y"),
          el("span", "rule"),
        ),
        body,
      );
      group.dataset.block = blockKey(lane, at);
      return group;
    });
  return el(
    "article",
    "lane",
    laneHead(lane),
    groups.length ? el("div", "pad", ...groups) : el("p", "muted pad", "No accessibility issues on this device"),
    runningBlock(lane)
      ? el("p", "muted small pad", `Block ${runningBlock(lane).name} is running. Its audit appears when it ends.`)
      : "",
  );
}

// ---- image viewer ----------------------------------------------------------

/** The Steps tab's images of a device: the screen each step acted on,
 * keyed by the step, with what it did there. */
function stepItems(lane) {
  return screens(lane).map((sc) => {
    const step = lane.steps.get(sc.at);
    return {
      key: sc.at,
      src: fileUrl(sc.frame.screenshot),
      caption: step ? `Before step ${sc.at} · ${STEP_WORDS[step.status] ?? ""}` : sc.end ? "End" : `Before step ${sc.at}`,
      shapes: step ? overlay(step) : [],
      screen: sc.frame.screen,
    };
  });
}

/** The Accessibility tab's marked screenshots of a device, keyed from 1. */
function a11yItems(lane) {
  return lane.blocks
    .flatMap((b) => b.audits.filter((a) => a.screenshot).map((a) => [b, a]))
    .map(([b, a], i) => ({
      key: i + 1,
      src: fileUrl(a.screenshot),
      caption: `Block ${b.name}: ${plural(a.issues.length, "issue")} marked`,
    }));
}

const viewer = (() => {
  const dialog = el("dialog", "viewer");
  dialog.setAttribute("aria-label", "Image viewer");
  const img = el("img");
  const marks = document.createElementNS(SVG, "svg");
  marks.setAttribute("class", "marks");
  marks.setAttribute("aria-hidden", "true");
  const stage = el("div", "viewer-stage", el("div", "viewer-frame", img, marks));
  // Focus lands here on opening, not on the first link or button.
  stage.tabIndex = -1;
  stage.autofocus = true;
  const title = el("span", "viewer-title");
  const count = el("span", "mono muted small");
  const original = el("a", "small", "Open original");
  original.target = "_blank";
  const button = (name, label) => {
    const b = el("button", `icon-link viewer-${name}`, icon(name));
    b.title = label;
    b.setAttribute("aria-label", label);
    return b;
  };
  const prev = button("prev", "Previous image (←)");
  const next = button("next", "Next image (→)");
  const close = button("close", "Close (Esc)");
  dialog.append(
    el("div", "viewer-bar", title, count, el("span", "spacer"), original, close),
    el("div", "viewer-body", prev, stage, next),
  );
  document.body.append(dialog);
  return { dialog, img, marks, stage, title, count, original, prev, next, close, items: [], at: 0, laneId: null };
})();

function openViewer(id, n) {
  ui.view = { device: id.split("|")[1], n };
  writeHash();
  render();
}

/** Open, move or close the viewer as `ui.view` says. */
function syncViewer() {
  const v = viewer;
  if (!ui.view) {
    if (v.dialog.open) v.dialog.close();
    return;
  }
  const lane = shown.lanes.find((l) => laneId(l).split("|")[1] === ui.view.device);
  if (!lane || shown.tab === "recording") return;
  const items = shown.tab === "a11y" ? a11yItems(lane) : stepItems(lane);
  const at = items.findIndex((item) => item.key === ui.view.n);
  if (at < 0) return;
  v.items = items;
  v.at = at;
  v.laneId = laneId(lane);
  const item = items[at];
  // The Steps tab's frame is the one open, so closing leaves it there.
  if (shown.tab === "steps" && (ui.scrub.get(v.laneId) !== item.key || ui.after.has(v.laneId))) {
    if (ui.selected === null) ui.selected = entryKeyOf(lane);
    scrubTo(v.laneId, item.key);
    writeHash();
    schedule();
  }
  drawMarks(v.marks, ui.overlay && item.screen && item.shapes ? item.shapes : [], item.screen);
  if (v.img.getAttribute("src") !== item.src) {
    v.img.src = item.src;
    zoom(false);
  }
  v.img.alt = `${deviceName(lane.device)}: ${item.caption}`;
  v.title.textContent = `${deviceName(lane.device)} · ${item.caption}`;
  v.count.textContent = `${at + 1} / ${items.length}`;
  v.original.href = item.src;
  v.prev.disabled = at === 0;
  v.next.disabled = at === items.length - 1;
  if (!v.dialog.open) v.dialog.showModal();
}

function moveViewer(by) {
  const v = viewer;
  const item = v.items[v.at + by];
  if (!item || !ui.view) return;
  ui.view = { ...ui.view, n: item.key };
  writeHash();
  render();
}

/** Fit the image to the window, or show it at its own size to drag about. */
function zoom(actual, at) {
  const { stage, img } = viewer;
  stage.classList.toggle("actual", actual);
  if (actual && at) {
    stage.scrollLeft = at.x * img.naturalWidth - stage.clientWidth / 2;
    stage.scrollTop = at.y * img.naturalHeight - stage.clientHeight / 2;
  }
  updateZoomable();
}

/** Whether a click can change the size: not for an image that fits whole. */
function updateZoomable() {
  const { stage, img } = viewer;
  const fits = img.naturalWidth <= stage.clientWidth && img.naturalHeight <= stage.clientHeight;
  stage.classList.toggle("zoomable", !fits);
}

viewer.img.addEventListener("load", updateZoomable);
new ResizeObserver(updateZoomable).observe(viewer.stage);
viewer.prev.addEventListener("click", () => moveViewer(-1));
viewer.next.addEventListener("click", () => moveViewer(1));
viewer.close.addEventListener("click", () => viewer.dialog.close());
viewer.dialog.addEventListener("close", () => {
  if (!ui.view) return;
  ui.view = null;
  writeHash();
});
viewer.dialog.addEventListener("keydown", (event) => {
  const by = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
  if (!by) return;
  event.preventDefault();
  moveViewer(by);
});
// A click on the backdrop, outside the dialog's box, closes it.
viewer.dialog.addEventListener("click", (event) => {
  if (event.target === viewer.dialog) viewer.dialog.close();
});
{
  const { stage, img } = viewer;
  let drag = null;
  stage.addEventListener("pointerdown", (event) => {
    if (event.button !== 0) return;
    drag = { x: event.clientX, y: event.clientY, left: stage.scrollLeft, top: stage.scrollTop, moved: false };
    stage.setPointerCapture(event.pointerId);
  });
  stage.addEventListener("pointermove", (event) => {
    if (!drag) return;
    const dx = event.clientX - drag.x;
    const dy = event.clientY - drag.y;
    if (Math.abs(dx) + Math.abs(dy) > 4) drag.moved = true;
    if (drag.moved && stage.classList.contains("actual")) {
      stage.scrollLeft = drag.left - dx;
      stage.scrollTop = drag.top - dy;
    }
  });
  stage.addEventListener("pointerup", (event) => {
    const was = drag;
    drag = null;
    // The stage captures the pointer, so the event's target is the stage
    // even for a click on the picture: judge by where it landed.
    if (!was || was.moved) return;
    const actual = stage.classList.contains("actual");
    if (!actual && !stage.classList.contains("zoomable")) return;
    // Where on the picture, not its box: fitted, it is letterboxed.
    const box = img.getBoundingClientRect();
    const scale = actual ? 1 : Math.min(box.width / img.naturalWidth, box.height / img.naturalHeight);
    const w = img.naturalWidth * scale;
    const h = img.naturalHeight * scale;
    const x = (event.clientX - box.left - (box.width - w) / 2) / w;
    const y = (event.clientY - box.top - (box.height - h) / 2) / h;
    if (x < 0 || x > 1 || y < 0 || y > 1) return;
    zoom(!actual, { x, y });
  });
}

// ---- helpers -------------------------------------------------------------

/** Which entry a lane is shown under: its flow run, or the session. */
function entryKeyOf(lane) {
  return lane.run === null ? "session" : lane.run;
}

/** A lane as the URL names it: its entry, and its place among the
 * entry's devices, from 1. */
function laneId(lane) {
  const keys =
    lane.run === null
      ? [...model.lanes.values()].filter((l) => l.run === null).map((l) => l.key)
      : (model.runs.get(lane.run)?.lanes ?? []);
  return `${entryKeyOf(lane)}|${keys.indexOf(lane.key) + 1}`;
}

/** `android/Pixel 8` → `["android", "Pixel 8"]`. */
function splitDevice(device) {
  const cut = device.indexOf("/");
  return cut > 0 ? [device.slice(0, cut), device.slice(cut + 1)] : ["", device];
}

function deviceName(device) {
  return splitDevice(device)[1];
}

function fileName(path) {
  return path.split("/").at(-1);
}

function plural(n, word) {
  return `${n} ${word}${n === 1 ? "" : "s"}`;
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

/** `iteration 2` for a block run more than once, so its first run is
 * labelled too; nothing for a block run once. */
function iteration(lane, block) {
  const again = block.iteration > 0 || lane.blocks.some((b) => b !== block && b.name === block.name);
  return again ? `iteration ${block.iteration + 1}` : "";
}

/** Seconds to the millisecond, as `golem run` lists steps: `146.022s`. */
/** A time that counts up while it runs: whole seconds, so it ticks. */
function ticking(ms) {
  return ms === null ? "" : `${Math.floor(ms / 1000)}s`;
}

function seconds(ms) {
  return ms === null || ms === undefined ? "" : `${(ms / 1000).toFixed(3)}s`;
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
