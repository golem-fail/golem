// The run page. Each event of the run's events.jsonl arrives over
// server-sent events; for now the page lists them.
const run = document.getElementById("run");
const log = document.createElement("pre");
run.append(log);
new EventSource("events").onmessage = (e) => {
  log.append(`${e.lastEventId} ${e.data}\n`);
};
