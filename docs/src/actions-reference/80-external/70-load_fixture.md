### `load_fixture` — Load fixture data

Load a golem fixture from `__fixtures__/`, or a JSON or TOML file that the project already has. See
[reuse comparison](test-structure.md#reuse-subflow-vs-mixin-vs-fixture).

```toml
{ action = "load_fixture", fixture = "users", as = "test_user" }
# Access as ${test_user.email}, ${test_user.name}, etc.
```

| Field | Description |
|-------|-------------|
| `fixture` | A fixture name, such as `users` or `payments/card`, reads `__fixtures__/<fixture>.toml`, looked up from the flow's directory up to the project root. A value that starts with `/`, such as `/src/locale/ja.json`, is a `.json` or `.toml` file from the project root (required) |
| `as` | Variable name the loaded values are stored under (required) |
| `secret` | `true` masks every loaded value. A list of paths, such as `["api.token"]`, masks only those (optional) |

#### A fixture in `__fixtures__/`

A fixture is a TOML file in golem's format: a `[vars]` table, whose values can use `${fake:…}`, and a root `secret` list that names the keys of `[vars]` that golem masks in all output. A name that is not a key of `[vars]` fails the step, so a typo cannot leave a value unmasked. See [Secrets](test-structure.md#secrets).

```toml
# __fixtures__/qa.toml
secret = ["password"]

[vars]
email = "qa@example.test"
password = "staging-password"
```

#### A file from the project

A value that starts with `/` reads a file that the project keeps for itself, such as the app's locale files. The path is from the project root and needs its extension: `.json` or `.toml`. The whole file goes under `as`, as plain data. golem reads no `vars` or `secret` key in it and does not run `${fake:…}`. A path that leads outside the project fails.

To run one flow once per language, load the locale file by a variable:

```toml
{ action = "load_fixture", fixture = "/src/locale/${locale}.json", as = "t" }
{ action = "tap", on_text = "${t.auth.signupCta}" }
```

Numbers, `true`/`false` and dates become text, and JSON `null` becomes empty text. A list item is reached by its index: `${t.steps.0}`. A key that the file does not have fails the step, and the error names the key and the file.

#### `secret` on the step

A project file cannot hold golem's `secret` list, so the step can name what to mask: `secret = true` masks every value, and `secret = ["token", "auth.password"]` masks those paths. A path to a table masks every value under it.

```toml
{ action = "load_fixture", fixture = "/config/staging.json", as = "env", secret = ["api.token"] }
```

For a fixture in `__fixtures__/`, the step's list adds to the fixture's own `secret` list. A path in the step's list that the file does not have fails the step.
