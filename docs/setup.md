<!-- Generated from docs/src/setup/ — edit the parts there, then run `GOLEM_UPDATE_DOCS=1 cargo nextest run -p golem-docs`. -->
# Set Up a Project

*From an empty directory to a passing flow.*

← [Back to README](../README.md) · See also [Test Structure](test-structure.md) · [App Install](app-install.md)

The steps in order. Each step links to the page that has the detail.

## Contents

- [1. `golem.toml` and the app](#1-golemtoml-and-the-app)
- [2. The install script](#2-the-install-script)
- [3. The first flow](#3-the-first-flow)
- [4. First-launch prompts](#4-first-launch-prompts)

## 1. `golem.toml` and the app
<!-- summary: golem init, then the app's [[apps]] entry -->

`golem init` writes `golem.toml`, `flows/`, `__fixtures__/`, `__mixins__/` and `.golem/`, and adds `.golem/` to `.gitignore`. Add each app to `[[apps]]`. Flows and steps refer to it by its `name`:

```toml
[[apps]]
name = "app"
bundle = "com.example.myapp"      # Expo: ios.bundleIdentifier / android.package in app.json
```

See [Project config](test-structure.md#project-config-golemtoml) and the [apps registry](app-install.md#project-level-apps-registry).

## 2. The install script
<!-- summary: golem install-script writes it; golem runs it before each flow -->

Without a script, golem expects the app to be installed already. A script builds and installs it before each flow:

```bash
golem install-script --list                                  # templates
golem install-script --template expo --app app --path .      # no prompts; adds it to [[apps]]
golem install-script --print expo                            # or: the template on stdout
```

See [Quick start](app-install.md#quick-start) and [Frameworks](app-install.md#frameworks-the-scaffold-supports). `golem doctor` checks the tools the scripts and golem need.

## 3. The first flow
<!-- summary: golem create, or record one over MCP; then golem run -->

`golem create <name>` writes `flows/<name>.test.toml`. Its `[[flow.apps.devices]]` say where it runs. See [Flow](test-structure.md#flow).

From an agent over MCP: `session_open`, record steps with `act`, then `export_flow` writes the checked file.

```bash
golem run flows/                       # every flow
golem run flows/x.test.toml --device "iPhone 17"   # one device when several run
```

See [`golem run`](cli-reference.md#golem-run).

## 4. First-launch prompts
<!-- summary: Preset permissions so prompts never show, or answer them in the flow -->

A fresh app often asks for notifications, tracking (iOS) or location at launch. Preset them on the app, so no prompt shows:

```toml
[[flow.apps]]
name = "app"
permissions = { notifications = "allow", tracking = "deny" }
```

To test a prompt, set it to `ask` and answer it with `accept_alert` or `dismiss_alert`. See [App permissions](actions-reference.md#app-permissions) for the modes and the iOS tools they need.

A prompt you cannot preset, such as one from a third-party SDK, may or may not show. Branch on it, with a `timeout` and an else:

```toml
[[block]]
name = "start"
steps = [{ action = "launch", app = "app" }]
branch = [
  { if_alert = "*", timeout = 5000, goto = "answer_prompt" },
  { goto = "home" },
]
```

See [Branching](test-structure.md#branching) and [Alerts](actions-reference.md#alerts). [`clear_data`](actions-reference.md#clear_data--clear-app-data) does not bring back every prompt on iOS; it lists what it resets.
