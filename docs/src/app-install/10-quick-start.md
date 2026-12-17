## Quick start
<!-- summary: golem install-script, and --print / --template without a terminal -->

```bash
golem install-script      # interactive: choose framework, answer prompts
```

The scaffold writes `scripts/install-<app>-<platform>.sh` (for native iOS/Android) or `scripts/install-<app>.sh` (for cross-platform frameworks like Tauri and Expo) and can auto-update `golem.toml`.

**Without a terminal** (for example from an agent), use one of these:

```bash
golem install-script --list           # the frameworks that have a template
golem install-script --print expo     # write the Expo template to stdout, then fill in its {{VALUES}}
golem install-script --template expo --app mobile --path apps/mobile
```

With `--template`, the command asks nothing. Each value that no flag gives is the default its prompt would show, detected from the project as the prompt detects it. golem adds the script to the app's `[[apps]]` entry in `golem.toml`, if there is one. `--app` is the app's name in `[[apps]]` (default `app`). `--path` is the app's project directory. For `native-ios`, `--path` is the `.xcodeproj` or `.xcworkspace`, or a directory that has one. The templates are in [Frameworks the scaffold supports](#frameworks-the-scaffold-supports).

**Monorepos:** a repository can have many apps. Run the command once for each app, with its own `--app` and `--path`, or loop over the `[[apps]]` of `golem.toml`:

```bash
golem install-script --template expo --app mobile --path apps/mobile
golem install-script --template expo --app provider  --path apps/provider-app
```

### Upgrading a script

A scaffolded script has two parts. The lines between `# >>> golem:config` and `# <<< golem:config` are yours: the values the prompts filled in, and anything you add there. The rest is golem's template, and a stamp line under the shebang records which template it came from and a hash of golem's part.

```bash
golem install-script --upgrade                            # every install_script in golem.toml
golem install-script --upgrade scripts/install-mobile.sh  # one script
```

An upgrade keeps the config block as it is, replaces the rest with this golem's template, and lists any settings the new template reads that the old one didn't. Your version control holds the old copy.

`golem doctor` warns when a script came from an older golem's template, and when it was changed outside its config block. golem runs the script either way. Upgrading a script changed outside its block needs `--force`, which replaces those changes. A script that kept its config block but lost its stamp line counts as changed too, and needs `--template <framework>` as well, since the stamp named it. A script with neither (written by hand, or scaffolded before stamps) has nothing to keep: scaffold a new one with `--force` and copy your settings across.

### Hooks

For a step of your own around the build, define a hook function in the config block instead of editing golem's part, so the script still upgrades:

```bash
# >>> golem:config
EXPO_DIR="./mobile"
golem_pre_build() { pnpm codegen; }
golem_post_install() { ./scripts/seed-app.sh "$2"; }
# <<< golem:config
```

| Hook | When it runs |
|---|---|
| `golem_pre_build` | After the script installs the project's dependencies, before it builds the app. Not in `install-only` mode, which builds nothing, nor when the Expo script reuses an EAS build. With `updates = "expo"`, the Expo script runs it before the export even when it reuses a build. |
| `golem_post_install` | After the app is installed on the device. |

A hook runs in the folder the script works in: the app's folder set in the config block (`EXPO_DIR`, `CAP_DIR`, `FLUTTER_DIR` and so on), or the project root for the native iOS and Android scripts. It gets the script's arguments: platform, device id, bundle id and mode. Its output goes to the install log. The script runs under `set -e`, so a command in a hook that fails fails the install, and golem shows its stderr. An undefined hook is skipped.
