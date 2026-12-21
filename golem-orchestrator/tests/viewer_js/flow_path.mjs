// Folds the events.jsonl in `log` (JSON on stdin, with a flow's `chart`)
// into the run page's model and prints each lane's path through the chart,
// for the Rust tests in viewer_model.rs.
import { readFileSync } from "node:fs";
import { apply, createModel, flowPath } from "../../src/viewer/web/model.mjs";

const { log, chart } = JSON.parse(readFileSync(0, "utf8"));
const model = createModel();
for (const line of log.split("\n")) {
  if (line.trim()) apply(model, JSON.parse(line));
}
const paths = [...model.lanes.values()].map((lane) => {
  const { blocks, edges } = flowPath(lane, chart);
  return {
    device: lane.device,
    blocks: Object.fromEntries([...blocks].sort(([a], [b]) => a - b)),
    edges: [...edges].sort((a, b) => a - b),
  };
});
process.stdout.write(JSON.stringify(paths));
