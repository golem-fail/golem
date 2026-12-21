// Folds an events.jsonl on stdin into the run page's model and prints its
// summary as JSON, for the Rust tests in viewer_model.rs.
import { readFileSync } from "node:fs";
import { apply, createModel, summary } from "../../src/viewer/web/model.mjs";

const model = createModel();
for (const line of readFileSync(0, "utf8").split("\n")) {
  if (line.trim()) apply(model, JSON.parse(line));
}
process.stdout.write(JSON.stringify(summary(model)));
