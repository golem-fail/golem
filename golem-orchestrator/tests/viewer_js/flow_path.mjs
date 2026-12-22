// Folds the events.jsonl in `log` (JSON on stdin, with a flow's `chart`)
// into the run page's model and prints each lane's path through the chart
// and the steps of its running block still to run,
// for the Rust tests in viewer_model.rs.
import { readFileSync } from "node:fs";
import { apply, createModel, flowPath, pendingSteps } from "../../src/viewer/web/model.mjs";

const { log, chart } = JSON.parse(readFileSync(0, "utf8"));
const model = createModel();
for (const line of log.split("\n")) {
  if (line.trim()) apply(model, JSON.parse(line));
}
const paths = [...model.lanes.values()].map((lane) => {
  const { blocks, edges } = flowPath(lane, chart);
  const pending = pendingSteps(lane, chart).map((s) => s.action);
  return {
    device: lane.device,
    blocks: Object.fromEntries([...blocks].sort(([a], [b]) => a - b)),
    edges: [...edges].sort((a, b) => a - b),
    ...(pending.length ? { pending } : {}),
  };
});
process.stdout.write(JSON.stringify(paths));
