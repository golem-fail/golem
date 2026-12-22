## Script contract
<!-- summary: The arguments: $1 platform, $2 device id, $3 bundle id, $4 mode -->

Golem invokes the script from the project root with three or four positional args:

```text
script.sh <platform> <device_udid> <bundle_id> [install-only]
```

- `platform`: `"ios"` or `"android"`
- `device_udid`: simulator UDID / emulator serial / physical device identifier
- `bundle_id`: from `[[apps]]` or `[[flow.apps]]`; with a `{ ios, android }` table, the id for `platform`
- `install-only` (mode): the app is already built, so skip the build and install the last artifact. golem passes it to each later device in a run that shares the platform and bundle id, and when it retries an install after a transient device error. A script that ignores it builds again, which is slower but still correct.

Exit 0 = success, golem launches the app. Nonzero = flow fails with the script's stderr captured; subsequent flows using the same `(device, bundle)` pair are skipped.

Stdout is discarded. Stderr is streamed live and shows up in:

- Human output: `[install <app>]` prefix
- `results.json` / `results.toon` / `results.xml`: under the top-level `installs` list, with success/duration/exit_code/error

### Environment

The script inherits golem's environment, plus:

- **`GOLEM_REBUILD`** — `"1"` when the run passed `--rebuild`, else `"0"`. A golem-injected builtin (the `GOLEM_` prefix is reserved for these). Lets a script that owns a remote/build cache force a fresh build; scripts that ignore it are unaffected.
- **Your `install_env`** — any key/values you declare on the app (see below).
