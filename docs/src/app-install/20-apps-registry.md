## Project-level `[[apps]]` registry
<!-- summary: Declare each app once in golem.toml [[apps]]; flows inherit it -->

Declare each app once in `golem.toml`. Flows reference by `name` and inherit everything else:

```toml
# golem.toml
[[apps]]
name = "app"
bundle = "com.example.app"
install_script = { ios = "scripts/install-app-ios.sh", android = "scripts/install-app-android.sh" }
install_timeout_ms = 2400000  # optional override (default 1800000 = 30 min)
```

```toml
# flow.test.toml
[[flow.apps]]
name = "app"       # inherits bundle + install_script + install_timeout_ms from [[apps]]

[[flow.apps.devices]]
os = "ios:latest"
type = "phone"
```

Flow-level fields override project-level ones when both are set.

When the iOS bundle id and the Android application id differ, `bundle` takes a table, like `install_script`:

```toml
[[apps]]
name = "app"
bundle = { ios = "com.example.app", android = "com.example.app.android" }
```

Flows, `golem tree --app app` and MCP sessions name the app once, and golem uses the id for the platform of the device it runs on. The install script gets that id too. A flow whose app runs on a platform the table has no id for fails validation.
