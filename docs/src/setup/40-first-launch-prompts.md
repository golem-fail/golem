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
