## 3. The first flow
<!-- summary: golem create, or record one over MCP; then golem run -->

`golem create <name>` writes `flows/<name>.test.toml`. Its `[[flow.apps.devices]]` say where it runs. See [Flow](test-structure.md#flow).

From an agent over MCP: `session_open`, record steps with `act`, then `export_flow` writes the checked file.

```bash
golem run flows/                       # every flow
golem run flows/x.test.toml --device "iPhone 17"   # one device when several run
```

See [`golem run`](cli-reference.md#golem-run).
