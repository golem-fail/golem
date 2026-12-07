## 1. `golem.toml` and the app
<!-- summary: golem init, then the app's [[apps]] entry -->

`golem init` writes `golem.toml`, `flows/`, `__fixtures__/`, `__mixins__/` and `.golem/`, and adds `.golem/` to `.gitignore`. Add each app to `[[apps]]`. Flows and steps refer to it by its `name`:

```toml
[[apps]]
name = "app"
bundle = "com.example.myapp"      # Expo: ios.bundleIdentifier / android.package in app.json
```

See [Project config](test-structure.md#project-config-golemtoml) and the [apps registry](app-install.md#project-level-apps-registry).
