//! `golem install-script`: scaffolds a bash install script for a supported
//! framework.
//!
//! In a terminal, `dialoguer` asks for each value. With `--template`, each
//! value is its prompt's default, so the command runs without prompts.
//! `--print` writes a template to stdout.

#![allow(clippy::disallowed_macros)] // a command renderer: stdout is its output

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, Input, Select};

use crate::cli::InstallScriptArgs;
use crate::install_stamp::{self, Stamp};
use crate::scaffold::{
    render_install_script, update_golem_toml_install_script, write_install_script, InstallFramework,
};

const OTHER_LABEL: &str = "Other (type manually)";

/// Each template, with the line the prompt and `--list` show.
const FRAMEWORKS: [(&str, InstallFramework); 8] = [
    (
        "native-ios     (Xcode / xcodebuild)",
        InstallFramework::NativeIos,
    ),
    (
        "native-android (Gradle / adb)",
        InstallFramework::NativeAndroid,
    ),
    ("tauri          (Tauri 2.x mobile)", InstallFramework::Tauri),
    (
        "expo           (Expo — managed React Native w/ prebuild)",
        InstallFramework::Expo,
    ),
    (
        "capacitor      (Capacitor / Ionic)",
        InstallFramework::Capacitor,
    ),
    (
        "kmp            (Kotlin Multiplatform / Compose Multiplatform)",
        InstallFramework::Kmp,
    ),
    (
        "nativescript   (NativeScript 8+)",
        InstallFramework::NativeScript,
    ),
    ("flutter        (Flutter 3.19+)", InstallFramework::Flutter),
];

/// Where each value comes from: the user at a terminal, or each prompt's
/// default.
enum Ask {
    Terminal(Box<ColorfulTheme>),
    Defaults,
}

impl Ask {
    fn select<S: ToString>(&self, prompt: &str, items: &[S], default: usize) -> Result<usize> {
        match self {
            Ask::Terminal(theme) => Ok(Select::with_theme(&**theme)
                .with_prompt(prompt)
                .items(items)
                .default(default)
                .interact()?),
            Ask::Defaults => Ok(default),
        }
    }

    /// A text value. Without a default, the user must type one, and
    /// `--template` cannot give one.
    fn input(&self, prompt: &str, default: Option<String>, allow_empty: bool) -> Result<String> {
        match (self, default) {
            (Ask::Defaults, Some(d)) => Ok(d),
            (Ask::Defaults, None) => bail!("no default for {prompt:?}: pass --path"),
            (Ask::Terminal(theme), default) => {
                let mut input = Input::<String>::with_theme(&**theme)
                    .with_prompt(prompt)
                    .allow_empty(allow_empty);
                if let Some(d) = default {
                    input = input.default(d);
                }
                if !allow_empty {
                    input = input.validate_with(|s: &String| -> std::result::Result<(), &str> {
                        if s.trim().is_empty() {
                            Err("required")
                        } else {
                            Ok(())
                        }
                    });
                }
                Ok(input.interact_text()?)
            }
        }
    }

    fn confirm(&self, prompt: &str, default: bool) -> Result<bool> {
        match self {
            Ask::Terminal(theme) => Ok(Confirm::with_theme(&**theme)
                .with_prompt(prompt)
                .default(default)
                .interact()?),
            Ask::Defaults => Ok(default),
        }
    }

    /// The project directory: `--path`, else one that discovery `found`
    /// (the first one without a terminal), else one the user types.
    fn dir(
        &self,
        path: Option<&str>,
        found: Vec<String>,
        prompt: &str,
        none_prompt: &str,
        none_default: Option<String>,
    ) -> Result<String> {
        if let Some(p) = path {
            return Ok(p.to_string());
        }
        if found.is_empty() {
            return self.input(none_prompt, none_default, false);
        }
        let mut items = found;
        items.push(OTHER_LABEL.into());
        let idx = self.select(prompt, &items, 0)?;
        if idx == items.len() - 1 {
            self.input("Enter path", None, false)
        } else {
            Ok(items.swap_remove(idx))
        }
    }
}

/// Entry point for `golem install-script`.
pub fn run(args: &InstallScriptArgs) -> Result<()> {
    if args.list {
        for (line, _) in FRAMEWORKS {
            println!("{line}");
        }
        return Ok(());
    }
    if let Some(framework) = args.print {
        print!("{}", render_install_script(framework, &[])?);
        return Ok(());
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Some(dir) = &args.expo_updates_plugin {
        let wrote = write_expo_updates_plugin(&cwd.join(dir), args.force)?;
        let shown = Path::new(dir).join(EXPO_UPDATES_PLUGIN_PATH);
        match wrote {
            PluginWrite::Unchanged => println!("✓ {} is up to date", shown.display()),
            PluginWrite::Written => {
                println!("✓ wrote {}", shown.display());
                println!(
                    "  add './{EXPO_UPDATES_PLUGIN_PATH}' to the plugins of the app config \
                     variant golem serves updates to"
                );
            }
        }
        return Ok(());
    }
    if let Some(target) = &args.upgrade {
        let ask = if crate::terminal::is_interactive() {
            Ask::Terminal(Box::default())
        } else {
            Ask::Defaults
        };
        return upgrade(&ask, target, args.force, args.template, &cwd);
    }
    let ask = match args.template {
        Some(_) => Ask::Defaults,
        None => {
            let frameworks: Vec<&str> = InstallFramework::ALL.map(|f| f.label()).to_vec();
            crate::terminal::require_with(
                "golem install-script",
                &[
                    (
                        "golem install-script --print FRAMEWORK",
                        "read a template, then adapt it",
                    ),
                    (
                        "golem install-script --template FRAMEWORK --app NAME --path DIR",
                        "write one without prompts",
                    ),
                    (
                        "golem install-script --upgrade [PATH]",
                        "update scripts to this golem's templates",
                    ),
                ],
                &format!("frameworks: {}", frameworks.join(", ")),
            )?;
            Ask::Terminal(Box::default())
        }
    };
    scaffold(&ask, args, &cwd)
}

/// `--upgrade`: the script at `target`, or with an empty `target` each
/// `install_script` in golem.toml. A script that fails doesn't stop the rest.
fn upgrade(
    ask: &Ask,
    target: &str,
    force: bool,
    template: Option<InstallFramework>,
    cwd: &Path,
) -> Result<()> {
    if !target.is_empty() {
        return upgrade_one(ask, &cwd.join(target), target, force, template);
    }
    let crate::project_setup::Setup::Project { toml, apps } = crate::project_setup::check(cwd)
    else {
        bail!("no loadable golem.toml here or above: pass the script's path to --upgrade");
    };
    let root = toml.parent().unwrap_or(Path::new("."));
    let mut paths: Vec<String> = apps
        .into_iter()
        .flat_map(|a| a.scripts)
        .map(|(p, _)| p)
        .collect();
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        bail!("golem.toml names no install_script");
    }
    let mut failed = 0;
    for p in &paths {
        if let Err(e) = upgrade_one(ask, &root.join(p), p, force, template) {
            eprintln!("✗ {e:#}");
            failed += 1;
        }
    }
    if failed > 0 {
        bail!("{failed} of {} install scripts not upgraded", paths.len());
    }
    Ok(())
}

/// Rewrite one script from its template, keeping its config block.
fn upgrade_one(
    ask: &Ask,
    path: &Path,
    shown: &str,
    force: bool,
    template: Option<InstallFramework>,
) -> Result<()> {
    let old = std::fs::read_to_string(path).with_context(|| format!("read {shown}"))?;
    let framework = match install_stamp::check(&old)? {
        Stamp::Unstamped => bail!(
            "{shown} has no `golem-install-script` stamp and no golem:config block, so \
             there is nothing to keep: scaffold a new one with `golem install-script --force` \
             and copy your settings across"
        ),
        Stamp::StampRemoved if !force => bail!(
            "{shown} lost its `golem-install-script` stamp line, so it counts as changed \
             outside its golem:config block: `golem install-script --upgrade {shown} --force \
             --template <framework>` replaces those changes"
        ),
        Stamp::StampRemoved => template.with_context(|| {
            format!(
                "{shown} has no stamp naming its template: add `--template <framework>` \
                 (one of {})",
                InstallFramework::ALL.map(|f| f.label()).join(", ")
            )
        })?,
        Stamp::Current(_) => {
            println!("✓ {shown} is current");
            return Ok(());
        }
        Stamp::Edited(f) if !force => bail!(
            "{shown} was changed outside its golem:config block: \
             `golem install-script --upgrade {shown} --force` replaces those changes \
             with the current {} template",
            f.label()
        ),
        Stamp::Edited(f) | Stamp::Stale(f) => f,
    };
    let up = install_stamp::upgrade(&old, framework).with_context(|| {
        format!("{shown}: scaffold a new one with `golem install-script --force` instead")
    })?;
    if !ask.confirm(
        &format!(
            "Upgrade {shown} to this golem's {} template, keeping its config block?",
            framework.label()
        ),
        true,
    )? {
        println!("- skipped {shown}");
        return Ok(());
    }
    std::fs::write(path, &up.text).with_context(|| format!("write {shown}"))?;
    println!("✓ upgraded {shown}");
    if !up.new_settings.is_empty() {
        println!(
            "  new settings it reads (set them in the config block, install_env or the shell): {}",
            up.new_settings.join(", ")
        );
    }
    Ok(())
}

fn scaffold(ask: &Ask, args: &InstallScriptArgs, cwd: &Path) -> Result<()> {
    let framework = match args.template {
        Some(f) => f,
        None => {
            let labels: Vec<&str> = FRAMEWORKS.iter().map(|(l, _)| *l).collect();
            FRAMEWORKS[ask
                .select("Framework", &labels, 0)
                .context("framework selection cancelled")?]
            .1
        }
    };

    // app_name is used for: default output filename, iOS scheme default,
    // and as the name key when we scaffold an [[apps]] entry in golem.toml.
    // Bundle id is asked later, only if the user opts into updating golem.toml;
    // a framework that names it in its config gives that prompt's default.
    let app_name = match &args.app {
        Some(a) => a.clone(),
        None => ask.input(
            "App name (matches [[apps]] and [[flow.apps]] name)",
            Some("app".into()),
            false,
        )?,
    };
    // For native-{ios,android}, include platform in default filename so the
    // same app can have separate scripts. Cross-platform frameworks don't.
    let output_path_str = ask.input(
        "Output path",
        Some(default_output_path(framework, &app_name)),
        false,
    )?;
    let output_path = cwd.join(&output_path_str);
    if output_path.exists() && !args.force {
        let stamped = std::fs::read_to_string(&output_path)
            .ok()
            .and_then(|t| install_stamp::framework_of(&t))
            .is_some();
        if stamped
            && matches!(ask, Ask::Terminal(_))
            && ask.confirm(
                &format!("{output_path_str} exists. Upgrade it, keeping its config block?"),
                true,
            )?
        {
            return upgrade_one(ask, &output_path, &output_path_str, false, None);
        }
        bail!(
            "{output_path_str} exists: `golem install-script --upgrade {output_path_str}` \
             updates it and keeps its config block; `--force` overwrites it"
        );
    }
    let path = args.path.as_deref();
    let dir_default = Some(".".to_string());

    let mut placeholders: Vec<(&'static str, String)> = Vec::new();
    let mut bundle_default: Option<golem_parser::BundleId> = None;

    match framework {
        InstallFramework::NativeIos => {
            // `--path` names the project or workspace, or a directory that
            // has one.
            let search = path.map_or_else(|| cwd.to_path_buf(), |p| cwd.join(p));
            let is_bundle = |p: &str| p.ends_with(".xcodeproj") || p.ends_with(".xcworkspace");
            let found: Vec<String> = discover_xcode_projects(&search, 5)
                .iter()
                .map(|p| {
                    p.strip_prefix(cwd)
                        .unwrap_or(p)
                        .to_string_lossy()
                        .to_string()
                })
                .collect();
            let project = match path {
                Some(p) if is_bundle(p) => p.to_string(),
                _ if matches!(ask, Ask::Defaults) && found.is_empty() => bail!(
                    "no .xcodeproj or .xcworkspace under {}: pass --path to one",
                    search.display()
                ),
                _ => ask.dir(
                    None,
                    found,
                    "Xcode project or workspace",
                    "Xcode project or workspace path (e.g. MyApp.xcodeproj)",
                    None,
                )?,
            };

            let schemes = discover_xcode_schemes(&cwd.join(&project).to_string_lossy());
            let scheme = if schemes.is_empty() {
                ask.input("Xcode scheme", Some(app_name.clone()), false)?
            } else if schemes.len() == 1 {
                println!("  using scheme: {}", schemes[0]);
                schemes[0].clone()
            } else {
                let mut items = schemes.clone();
                items.push(OTHER_LABEL.into());
                let idx = ask.select("Xcode scheme", &items, 0)?;
                if idx == items.len() - 1 {
                    ask.input("Enter scheme", None, false)?
                } else {
                    items[idx].clone()
                }
            };
            let config_items = ["Debug", "Release"];
            let config_idx = ask.select("Configuration", &config_items, 0)?;
            placeholders.push(("XCODE_PROJECT", project));
            placeholders.push(("XCODE_SCHEME", scheme));
            placeholders.push(("CONFIGURATION", config_items[config_idx].into()));
        }
        InstallFramework::NativeAndroid => {
            let gradle_root = ask.dir(
                path,
                discover_android_roots(cwd, 5),
                "Gradle project root",
                "Gradle project root (directory with settings.gradle)",
                dir_default,
            )?;
            let module = ask.input(
                "Module name (gradle submodule, e.g. 'app')",
                Some("app".into()),
                false,
            )?;
            placeholders.push(("GRADLE_ROOT", gradle_root));
            placeholders.push(("MODULE_NAME", module));
        }
        InstallFramework::Tauri => {
            let tauri_dir = ask.dir(
                path,
                discover_tauri_dirs(cwd, 5),
                "Tauri project directory",
                "Tauri project directory (contains src-tauri/)",
                dir_default,
            )?;

            // Detect package manager from lockfile in the tauri dir.
            let pm_items = [
                ("npx tauri", "npm (npx)"),
                ("yarn tauri", "yarn"),
                ("pnpm tauri", "pnpm"),
                ("bun tauri", "bun"),
                ("cargo tauri", "cargo (direct)"),
            ];
            let default_idx = detect_package_manager(&cwd.join(&tauri_dir), &pm_items);
            let pm_idx = ask.select(
                "Tauri CLI runner",
                &pm_items.iter().map(|(_, label)| *label).collect::<Vec<_>>(),
                default_idx,
            )?;
            let tauri_cmd = pm_items[pm_idx].0.to_string();

            let ios_scheme =
                ask.input("iOS scheme name", Some(format!("{}_iOS", app_name)), false)?;
            // Frontend dependency install, detected from lockfiles
            // INDEPENDENTLY of the Tauri CLI runner: `cargo tauri` is a normal
            // choice in a project whose frontend is still npm, so deriving one
            // from the other would get it wrong. Empty when the project has no
            // package.json — a Tauri app with no JS frontend has nothing to
            // install, and the script skips the step rather than guessing.
            let project_dir = cwd.join(&tauri_dir);
            let pm_install = if project_dir.join("package.json").exists() {
                let install_items = [
                    ("npm install", "npm"),
                    ("yarn", "yarn"),
                    ("pnpm install", "pnpm"),
                    ("bun install", "bun"),
                ];
                install_items[detect_package_manager(&project_dir, &install_items)]
                    .0
                    .to_string()
            } else {
                String::new()
            };

            placeholders.push(("TAURI_DIR", tauri_dir));
            placeholders.push(("IOS_SCHEME", ios_scheme));
            placeholders.push(("TAURI_CMD", tauri_cmd));
            placeholders.push(("PM_INSTALL", pm_install));
        }
        InstallFramework::Expo => {
            let expo_dir = ask.dir(
                path,
                discover_expo_dirs(cwd, 5),
                "Expo project directory",
                "Expo project directory (contains app.json / app.config.*)",
                dir_default,
            )?;

            // Package-manager runner + install command, detected from lockfiles.
            // (runner, install, label). detect_package_manager matches on the
            // runner prefix (npx/yarn/pnpm/bun), so it works for Expo too.
            let pm_items = [
                ("npx expo", "npm install", "npm (npx)"),
                ("yarn expo", "yarn", "yarn"),
                ("pnpm expo", "pnpm install", "pnpm"),
                ("bunx expo", "bun install", "bun"),
            ];
            let detect_items: Vec<(&str, &str)> =
                pm_items.iter().map(|(r, _, l)| (*r, *l)).collect();
            let default_idx = detect_package_manager(&cwd.join(&expo_dir), &detect_items);
            let pm_idx = ask.select(
                "Package manager",
                &pm_items.iter().map(|(_, _, l)| *l).collect::<Vec<_>>(),
                default_idx,
            )?;
            let (pm_runner, pm_install, _) = pm_items[pm_idx];

            // Expo derives the scheme from the app's name in its own way, so
            // a guess here is often wrong; the script reads it from the
            // generated project when this is empty.
            let ios_scheme = ask.input(
                "iOS scheme name (empty: read it from the generated project)",
                Some(String::new()),
                true,
            )?;
            bundle_default = expo_bundle_id(&cwd.join(&expo_dir));

            placeholders.push(("EXPO_DIR", expo_dir));
            placeholders.push(("PM_RUNNER", pm_runner.to_string()));
            placeholders.push(("PM_INSTALL", pm_install.to_string()));
            placeholders.push(("IOS_SCHEME", ios_scheme));
        }
        InstallFramework::Capacitor => {
            let cap_dir = ask.dir(
                path,
                discover_capacitor_dirs(cwd, 5),
                "Capacitor project directory",
                "Capacitor project directory (contains capacitor.config.*)",
                dir_default,
            )?;
            let project = cwd.join(&cap_dir);

            // (cap runner, install, script runner, label)
            let pm_items = [
                ("npx cap", "npm install", "npm run", "npm (npx)"),
                ("yarn cap", "yarn", "yarn", "yarn"),
                ("pnpm cap", "pnpm install", "pnpm run", "pnpm"),
                ("bunx cap", "bun install", "bun run", "bun"),
            ];
            let detect_items: Vec<(&str, &str)> =
                pm_items.iter().map(|(r, _, _, l)| (*r, *l)).collect();
            let default_idx = detect_package_manager(&project, &detect_items);
            let pm_idx = ask.select(
                "Package manager",
                &pm_items.iter().map(|(_, _, _, l)| *l).collect::<Vec<_>>(),
                default_idx,
            )?;
            let (cap_cmd, pm_install, pm_run, _) = pm_items[pm_idx];

            let web_build = ask.input(
                "Web build command (empty for none)",
                Some(default_web_build(&project, pm_run)),
                true,
            )?;
            let web_dir = ask.input(
                "Web assets directory (webDir in the Capacitor config)",
                Some(detect_capacitor_web_dir(&project).unwrap_or_else(|| "www".into())),
                false,
            )?;

            placeholders.push(("CAP_DIR", cap_dir));
            placeholders.push(("CAP_CMD", cap_cmd.to_string()));
            placeholders.push(("PM_INSTALL", pm_install.to_string()));
            placeholders.push(("WEB_BUILD", web_build));
            placeholders.push(("WEB_DIR", web_dir));
        }
        InstallFramework::Kmp => {
            let kmp_dir = ask.dir(
                path,
                discover_kmp_dirs(cwd, 5),
                "Kotlin Multiplatform project root",
                "Kotlin Multiplatform project root (contains settings.gradle.kts)",
                dir_default,
            )?;
            let project = cwd.join(&kmp_dir);
            let android_module = ask.input(
                "Android app module",
                Some(detect_kmp_android_module(&project).unwrap_or_else(|| "composeApp".into())),
                false,
            )?;
            let ios_dir = ask.input(
                "Xcode app directory (relative to the project root)",
                Some(detect_kmp_ios_dir(&project).unwrap_or_else(|| "iosApp".into())),
                false,
            )?;
            let default_scheme = project
                .join(&ios_dir)
                .read_dir()
                .ok()
                .and_then(|entries| {
                    entries
                        .flatten()
                        .map(|e| e.path())
                        .find(|p| p.extension().is_some_and(|x| x == "xcodeproj"))
                })
                .and_then(|p| {
                    discover_xcode_schemes(&p.to_string_lossy())
                        .into_iter()
                        .next()
                })
                .unwrap_or_else(|| ios_dir.clone());
            let xcode_scheme = ask.input("Xcode scheme", Some(default_scheme), false)?;

            placeholders.push(("KMP_DIR", kmp_dir));
            placeholders.push(("ANDROID_MODULE", android_module));
            placeholders.push(("IOS_DIR", ios_dir));
            placeholders.push(("XCODE_SCHEME", xcode_scheme));
        }
        InstallFramework::NativeScript => {
            let ns_dir = ask.dir(
                path,
                discover_nativescript_dirs(cwd, 5),
                "NativeScript project directory",
                "NativeScript project directory (contains nativescript.config.*)",
                dir_default,
            )?;
            let project = cwd.join(&ns_dir);

            // (local CLI runner, install, label). A project that pins the
            // `nativescript` CLI runs it through its package manager.
            let pm_items = [
                ("npx ns", "npm install", "npm (npx)"),
                ("yarn ns", "yarn", "yarn"),
                ("pnpm ns", "pnpm install", "pnpm"),
                ("bunx ns", "bun install", "bun"),
            ];
            let detect_items: Vec<(&str, &str)> =
                pm_items.iter().map(|(r, _, l)| (*r, *l)).collect();
            let default_idx = detect_package_manager(&project, &detect_items);
            let pm_idx = ask.select(
                "Package manager",
                &pm_items.iter().map(|(_, _, l)| *l).collect::<Vec<_>>(),
                default_idx,
            )?;
            let (local_cmd, pm_install, _) = pm_items[pm_idx];
            let ns_cmd = ask.input(
                "NativeScript CLI command",
                Some(default_ns_cmd(&project, local_cmd)),
                false,
            )?;

            placeholders.push(("NS_DIR", ns_dir));
            placeholders.push(("NS_CMD", ns_cmd));
            placeholders.push(("PM_INSTALL", pm_install.to_string()));
        }
        InstallFramework::Flutter => {
            let flutter_dir = ask.dir(
                path,
                discover_flutter_dirs(cwd, 5),
                "Flutter project directory",
                "Flutter project directory (contains pubspec.yaml)",
                dir_default,
            )?;
            let flutter_cmd = ask.input(
                "Flutter CLI command",
                Some(default_flutter_cmd(&cwd.join(&flutter_dir)).to_string()),
                false,
            )?;

            placeholders.push(("FLUTTER_DIR", flutter_dir));
            placeholders.push(("FLUTTER_CMD", flutter_cmd));
        }
    }

    let ph_refs: Vec<(&str, &str)> = placeholders.iter().map(|(k, v)| (*k, v.as_str())).collect();
    write_install_script(&output_path, framework, &ph_refs).with_context(|| {
        format!(
            "failed to write install script to {}",
            output_path.display()
        )
    })?;
    println!("\n✓ wrote {output_path_str}");

    let golem_toml =
        golem_orchestrator::project::find_project_root(cwd).map(|p| p.join("golem.toml"));
    match golem_toml {
        Some(path) => {
            // Show relative path in the prompt rather than absolute noise.
            let display_path = pathdiff_relative(&path, cwd).unwrap_or_else(|| path.clone());
            let yes = ask.confirm(
                &format!("Add to [[apps]] in {}?", display_path.display()),
                true,
            )?;
            if yes {
                // Ask for bundle id only now — it's only needed when writing the
                // [[apps]] entry. Leave blank if the entry already has one.
                // Two ids can't be typed into one prompt, so a table read from
                // the app config is written as it is.
                let bundle_id = match bundle_default {
                    Some(table @ golem_parser::BundleId::PerPlatform { .. }) => {
                        println!("  Bundle ids from the app config: {table}");
                        Some(table)
                    }
                    single => {
                        let bundle_input = ask.input(
                            "Bundle id (optional — leave blank if already set in [[apps]])",
                            Some(single.map(|b| b.to_string()).unwrap_or_default()),
                            true,
                        )?;
                        let trimmed = bundle_input.trim();
                        (!trimmed.is_empty()).then(|| golem_parser::BundleId::from(trimmed))
                    }
                };

                let project_root = path.parent().unwrap_or(Path::new("."));
                let rel = pathdiff_relative(&output_path, project_root)
                    .unwrap_or_else(|| output_path.clone());
                let rel_str = rel.to_string_lossy().to_string();
                // Platform-specific for native, cross-platform for Tauri/Expo.
                let platform_key = platform_key_for(framework);
                update_golem_toml_install_script(
                    &path,
                    &app_name,
                    bundle_id.as_ref(),
                    &rel_str,
                    platform_key,
                )?;
                match platform_key {
                    Some(p) => println!(
                        "✓ updated {} with [[apps]] name=\"{}\" install_script.{} = \"{}\"",
                        display_path.display(),
                        app_name,
                        p,
                        rel_str
                    ),
                    None => println!(
                        "✓ updated {} with [[apps]] name=\"{}\" install_script = \"{}\"",
                        display_path.display(),
                        app_name,
                        rel_str
                    ),
                }
            } else {
                let snippet = install_script_snippet(framework, &output_path_str);
                println!(
                    "\nAdd to [[apps]] in golem.toml (or [[flow.apps]] in a flow file):\n  [[apps]]\n  name = \"{}\"\n  {}",
                    app_name, snippet
                );
            }
        }
        None => {
            println!(
                "\n(no golem.toml found — run `golem init` to create one, then add this app manually)"
            );
        }
    }

    Ok(())
}

/// The bundle id an Expo project's `app.json` gives its iOS and Android
/// apps: one id when they agree, else a table of both. A config in
/// `app.config.js`/`.ts` is code, and is not read.
fn expo_bundle_id(project: &Path) -> Option<golem_parser::BundleId> {
    let text = std::fs::read_to_string(project.join("app.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let config = json.get("expo").unwrap_or(&json);
    let ios = config
        .pointer("/ios/bundleIdentifier")
        .and_then(|v| v.as_str());
    let android = config.pointer("/android/package").and_then(|v| v.as_str());
    match (ios, android) {
        (Some(i), Some(a)) if i != a => Some(golem_parser::BundleId::PerPlatform {
            ios: Some(i.to_string()),
            android: Some(a.to_string()),
        }),
        (Some(id), _) | (None, Some(id)) => Some(id.into()),
        (None, None) => None,
    }
}

fn pathdiff_relative(path: &Path, base: &Path) -> Option<PathBuf> {
    let abs_path = path
        .canonicalize()
        .ok()
        .or_else(|| Some(path.to_path_buf()))?;
    let abs_base = base
        .canonicalize()
        .ok()
        .or_else(|| Some(base.to_path_buf()))?;

    let mut path_components = abs_path.components().peekable();
    let mut base_components = abs_base.components().peekable();

    while path_components.peek() == base_components.peek() && path_components.peek().is_some() {
        path_components.next();
        base_components.next();
    }

    let mut result = PathBuf::new();
    for _ in base_components {
        result.push("..");
    }
    for c in path_components {
        result.push(c.as_os_str());
    }
    if result.as_os_str().is_empty() {
        Some(PathBuf::from("."))
    } else {
        Some(result)
    }
}

/// Walk up to `max_depth` from `root` looking for `.xcworkspace` and
/// `.xcodeproj` bundles. Skips common noise (node_modules, build, .git, target).
fn discover_xcode_projects(root: &Path, max_depth: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_for(
        root,
        max_depth,
        &mut |p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.ends_with(".xcworkspace") || name.ends_with(".xcodeproj")
        },
        &mut out,
    );
    // Prefer .xcworkspace over .xcodeproj in same dir.
    out.sort_by(|a, b| {
        let a_ws = a.extension().map(|e| e == "xcworkspace").unwrap_or(false);
        let b_ws = b.extension().map(|e| e == "xcworkspace").unwrap_or(false);
        b_ws.cmp(&a_ws).then_with(|| a.cmp(b))
    });
    out
}

/// Walk for Gradle project roots (directories with `settings.gradle[.kts]`).
/// Returns relative path strings. Does NOT return submodule dirs — modules
/// are named by the user separately.
fn discover_android_roots(root: &Path, max_depth: usize) -> Vec<String> {
    let mut dirs = Vec::<PathBuf>::new();
    walk_for(
        root,
        max_depth,
        &mut |p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name == "settings.gradle" || name == "settings.gradle.kts"
        },
        &mut dirs,
    );
    let mut out: Vec<String> = dirs
        .iter()
        .filter_map(|p| p.parent())
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .map(|s| if s.is_empty() { ".".to_string() } else { s })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Walk for directories containing `src-tauri/`.
fn discover_tauri_dirs(root: &Path, max_depth: usize) -> Vec<String> {
    let mut tauri_children = Vec::<PathBuf>::new();
    walk_for(
        root,
        max_depth,
        &mut |p| p.is_dir() && p.file_name().and_then(|n| n.to_str()) == Some("src-tauri"),
        &mut tauri_children,
    );
    let mut out: Vec<String> = tauri_children
        .iter()
        .filter_map(|p| p.parent())
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .map(|s| if s.is_empty() { ".".to_string() } else { s })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Discover Expo project directories under `root` — dirs containing an
/// `app.json` or `app.config.{js,ts}`. Paths are returned relative to `root`.
fn discover_expo_dirs(root: &Path, max_depth: usize) -> Vec<String> {
    let mut hits = Vec::<PathBuf>::new();
    walk_for(
        root,
        max_depth,
        &mut |p| {
            p.is_file()
                && matches!(
                    p.file_name().and_then(|n| n.to_str()),
                    Some("app.json") | Some("app.config.js") | Some("app.config.ts")
                )
        },
        &mut hits,
    );
    let mut out: Vec<String> = hits
        .iter()
        .filter_map(|p| p.parent())
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .map(|s| if s.is_empty() { ".".to_string() } else { s })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Discover Capacitor project directories under `root` — dirs containing a
/// `capacitor.config.{ts,js,json}`. Paths are returned relative to `root`.
fn discover_capacitor_dirs(root: &Path, max_depth: usize) -> Vec<String> {
    let mut hits = Vec::<PathBuf>::new();
    walk_for(
        root,
        max_depth,
        &mut |p| {
            p.is_file()
                && matches!(
                    p.file_name().and_then(|n| n.to_str()),
                    Some("capacitor.config.ts")
                        | Some("capacitor.config.js")
                        | Some("capacitor.config.json")
                )
        },
        &mut hits,
    );
    let mut out: Vec<String> = hits
        .iter()
        .filter_map(|p| p.parent())
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .map(|s| if s.is_empty() { ".".to_string() } else { s })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Discover Kotlin Multiplatform project roots under `root`: dirs with a
/// `settings.gradle(.kts)`, a module whose build script applies the
/// multiplatform plugin, and a child dir holding an `.xcodeproj`.
fn discover_kmp_dirs(root: &Path, max_depth: usize) -> Vec<String> {
    let mut hits = Vec::<PathBuf>::new();
    walk_for(
        root,
        max_depth,
        &mut |p| {
            p.is_file()
                && matches!(
                    p.file_name().and_then(|n| n.to_str()),
                    Some("settings.gradle.kts") | Some("settings.gradle")
                )
        },
        &mut hits,
    );
    let mut out: Vec<String> = hits
        .iter()
        .filter_map(|p| p.parent())
        .filter(|dir| detect_kmp_ios_dir(dir).is_some() && has_multiplatform_module(dir))
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .map(|s| if s.is_empty() { ".".to_string() } else { s })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Child dirs of `project` that have a Gradle build script, with its text.
fn gradle_modules(project: &Path) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(project) else {
        return Vec::new();
    };
    let mut modules: Vec<(String, String)> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let dir = e.path();
            let text = std::fs::read_to_string(dir.join("build.gradle.kts"))
                .or_else(|_| std::fs::read_to_string(dir.join("build.gradle")))
                .ok()?;
            Some((e.file_name().to_string_lossy().into_owned(), text))
        })
        .collect();
    modules.sort();
    modules
}

fn has_multiplatform_module(project: &Path) -> bool {
    gradle_modules(project).iter().any(|(_, text)| {
        text.contains("kotlin(\"multiplatform\")")
            || text.contains("kotlinMultiplatform")
            || text.contains("org.jetbrains.kotlin.multiplatform")
    })
}

/// The module that applies the Android application plugin.
fn detect_kmp_android_module(project: &Path) -> Option<String> {
    gradle_modules(project)
        .into_iter()
        .find(|(_, text)| {
            text.contains("androidApplication") || text.contains("com.android.application")
        })
        .map(|(name, _)| name)
}

/// The child dir that holds the Xcode project (the wizard names it iosApp).
fn detect_kmp_ios_dir(project: &Path) -> Option<String> {
    let mut dirs: Vec<String> = std::fs::read_dir(project)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter(|e| {
            std::fs::read_dir(e.path()).is_ok_and(|mut inner| {
                inner.any(|i| {
                    i.is_ok_and(|i| i.path().extension().is_some_and(|x| x == "xcodeproj"))
                })
            })
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    dirs.sort();
    dirs.into_iter().next()
}

/// Discover NativeScript project directories under `root`: dirs with a
/// `nativescript.config.{ts,js}` (NativeScript 8+), or a `package.json`
/// that depends on `@nativescript/core`.
fn discover_nativescript_dirs(root: &Path, max_depth: usize) -> Vec<String> {
    let mut hits = Vec::<PathBuf>::new();
    walk_for(
        root,
        max_depth,
        &mut |p| {
            if !p.is_file() {
                return false;
            }
            match p.file_name().and_then(|n| n.to_str()) {
                Some("nativescript.config.ts") | Some("nativescript.config.js") => true,
                Some("package.json") => package_json_depends_on(p, "@nativescript/core"),
                _ => false,
            }
        },
        &mut hits,
    );
    let mut out: Vec<String> = hits
        .iter()
        .filter_map(|p| p.parent())
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .map(|s| if s.is_empty() { ".".to_string() } else { s })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether the `package.json` at `path` lists `dep` in any dependency table.
fn package_json_depends_on(path: &Path, dep: &str) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|v| {
            ["dependencies", "devDependencies"]
                .iter()
                .any(|table| v.get(table).and_then(|t| t.get(dep)).is_some())
        })
}

/// `local_cmd` (the package manager's runner) when the project pins the
/// `nativescript` CLI, else the global `ns`.
fn default_ns_cmd(project: &Path, local_cmd: &str) -> String {
    if package_json_depends_on(&project.join("package.json"), "nativescript") {
        local_cmd.to_string()
    } else {
        "ns".to_string()
    }
}

/// Discover Flutter app directories under `root`: dirs whose `pubspec.yaml`
/// depends on the Flutter SDK. A pure Dart package has a pubspec too, but no
/// `sdk: flutter` dependency.
fn discover_flutter_dirs(root: &Path, max_depth: usize) -> Vec<String> {
    let mut hits = Vec::<PathBuf>::new();
    walk_for(
        root,
        max_depth,
        &mut |p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()) == Some("pubspec.yaml")
                && pubspec_depends_on_flutter(p)
        },
        &mut hits,
    );
    let mut out: Vec<String> = hits
        .iter()
        .filter_map(|p| p.parent())
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        })
        .map(|s| if s.is_empty() { ".".to_string() } else { s })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether the pubspec at `path` declares an `sdk: flutter` dependency. Read
/// as text: the one line is all the scaffold needs, and a YAML parser would
/// be a new dependency for it.
fn pubspec_depends_on_flutter(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| t.lines().any(|l| l.trim() == "sdk: flutter"))
}

/// `fvm flutter` when the project pins its SDK with FVM, else `flutter`.
fn default_flutter_cmd(project: &Path) -> &'static str {
    if project.join(".fvmrc").is_file() || project.join(".fvm").is_dir() {
        "fvm flutter"
    } else {
        "flutter"
    }
}

/// The `webDir` a Capacitor project declares, read as text from its config.
/// A `.ts`/`.js` config is code, so this matches the common literal form
/// (`webDir: 'dist'`) only; anything else falls back to the caller's default.
fn detect_capacitor_web_dir(project: &Path) -> Option<String> {
    fn literal_web_dir(text: &str) -> Option<String> {
        let at = text.find("webDir")?;
        let rest = text[at + "webDir".len()..]
            .trim_start_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace());
        let rest = rest.strip_prefix(':')?.trim_start();
        let quote = rest
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\'' | '`'))?;
        let value = &rest[1..];
        value.find(quote).map(|end| value[..end].to_string())
    }
    [
        "capacitor.config.json",
        "capacitor.config.ts",
        "capacitor.config.js",
    ]
    .iter()
    .filter_map(|name| std::fs::read_to_string(project.join(name)).ok())
    .find_map(|text| literal_web_dir(&text))
}

/// `<pm_run> build` when the project's package.json has a `build` script,
/// else empty (no web build step).
fn default_web_build(project: &Path, pm_run: &str) -> String {
    let has_build = std::fs::read_to_string(project.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|v| v.pointer("/scripts/build").is_some());
    if has_build {
        format!("{pm_run} build")
    } else {
        String::new()
    }
}

/// Invoke `xcodebuild -list` on a project/workspace and parse scheme names.
/// Returns empty Vec if xcodebuild fails or produces no schemes.
fn discover_xcode_schemes(project_path: &str) -> Vec<String> {
    let flag = if project_path.ends_with(".xcworkspace") {
        "-workspace"
    } else {
        "-project"
    };
    let output = Command::new("xcodebuild")
        .args(["-list", flag, project_path])
        .output();
    let Ok(out) = output else { return Vec::new() };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_xcode_schemes(&text)
}

/// Parse scheme names out of `xcodebuild -list` output. Schemes are listed
/// one-per-line under a `Schemes:` header, terminated by a blank line.
fn parse_xcode_schemes(text: &str) -> Vec<String> {
    let mut schemes = Vec::new();
    let mut in_schemes = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("Schemes:") {
            in_schemes = true;
            continue;
        }
        if in_schemes {
            if t.is_empty() {
                break;
            }
            schemes.push(t.to_string());
        }
    }
    schemes
}

/// Recursive directory walk with a predicate and depth limit.
/// Does not descend into matched Xcode bundles (`.xcodeproj`, `.xcworkspace`)
/// or common noise (node_modules, build artifacts, etc.).
fn walk_for(
    dir: &Path,
    depth: usize,
    predicate: &mut dyn FnMut(&Path) -> bool,
    out: &mut Vec<PathBuf>,
) {
    if depth == 0 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // Skip common noise.
        if matches!(
            name,
            "node_modules"
                | "target"
                | ".git"
                | ".golem"
                | "build"
                | "DerivedData"
                | ".gradle"
                | "dist"
                | ".next"
                | ".cache"
        ) {
            continue;
        }
        if name.starts_with('.') && name != "." && name != ".." {
            continue;
        }
        if predicate(&path) {
            out.push(path.clone());
        }
        // Don't descend into Xcode bundles — their internals (e.g.
        // `.xcodeproj/project.xcworkspace`) are implementation details.
        if path.is_dir() && !name.ends_with(".xcodeproj") && !name.ends_with(".xcworkspace") {
            walk_for(&path, depth - 1, predicate, out);
        }
    }
}

/// The `pm_items` index of the package manager whose lockfile is nearest
/// `project`, or 0 (npm) when there is none.
fn detect_package_manager(project: &Path, pm_items: &[(&str, &str)]) -> usize {
    // bun first: a project moving to bun often keeps its old lockfile.
    const LOCKFILES: [(&str, &str); 5] = [
        ("bun.lockb", "bun"),
        ("bun.lock", "bun"),
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("package-lock.json", "npx"),
    ];
    lockfile_dirs(project)
        .iter()
        .find_map(|dir| {
            LOCKFILES
                .iter()
                .find(|(file, _)| dir.join(file).exists())
                .map(|(_, runner)| *runner)
        })
        .and_then(|runner| pm_items.iter().position(|(cmd, _)| cmd.starts_with(runner)))
        .unwrap_or(0)
}

/// Where a project's lockfile can be, nearest first: the project folder and
/// each folder above it up to the repo root, where a workspace keeps it.
fn lockfile_dirs(project: &Path) -> Vec<PathBuf> {
    let project = project
        .canonicalize()
        .unwrap_or_else(|_| project.to_path_buf());
    let ancestors: Vec<PathBuf> = project.ancestors().map(Path::to_path_buf).collect();
    match ancestors.iter().position(|d| d.join(".git").exists()) {
        Some(root) => ancestors[..=root].to_vec(),
        // Outside a repo there is no root to stop at, and a lockfile further
        // up (in a home folder, say) belongs to something else.
        None => ancestors.into_iter().take(2).collect(),
    }
}

fn sanitize_app_name_for_path(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Default suggested output path for the install script. Native frameworks
/// embed the platform so an app can keep separate ios/android scripts;
/// cross-platform frameworks (Tauri) use a single filename.
fn default_output_path(framework: InstallFramework, app_name: &str) -> String {
    let slug = sanitize_app_name_for_path(app_name);
    match framework {
        InstallFramework::NativeIos => format!("scripts/install-{slug}-ios.sh"),
        InstallFramework::NativeAndroid => format!("scripts/install-{slug}-android.sh"),
        InstallFramework::Tauri
        | InstallFramework::Expo
        | InstallFramework::Capacitor
        | InstallFramework::Kmp
        | InstallFramework::NativeScript
        | InstallFramework::Flutter => format!("scripts/install-{slug}.sh"),
    }
}

/// The `install_script.<platform>` key for a framework, or `None` for
/// cross-platform frameworks that write a bare `install_script` value.
fn platform_key_for(framework: InstallFramework) -> Option<&'static str> {
    match framework {
        InstallFramework::NativeIos => Some("ios"),
        InstallFramework::NativeAndroid => Some("android"),
        InstallFramework::Tauri
        | InstallFramework::Expo
        | InstallFramework::Capacitor
        | InstallFramework::Kmp
        | InstallFramework::NativeScript
        | InstallFramework::Flutter => None,
    }
}

/// The `install_script` TOML snippet to print when the user declines the
/// automatic golem.toml update. Platform-specific frameworks emit an inline
/// table keyed by platform; cross-platform frameworks emit a bare string.
fn install_script_snippet(framework: InstallFramework, output_path: &str) -> String {
    match platform_key_for(framework) {
        Some(p) => format!("install_script = {{ {p} = \"{output_path}\" }}"),
        None => format!("install_script = \"{output_path}\""),
    }
}

/// The Expo config plugin `--expo-updates-plugin` writes.
pub const EXPO_UPDATES_PLUGIN: &str =
    include_str!("../templates/expo-updates/golem-localhost-cleartext.js");
/// Where it goes, relative to the app's project directory.
pub const EXPO_UPDATES_PLUGIN_PATH: &str = "plugins/golem-localhost-cleartext.js";

#[derive(Debug, PartialEq, Eq)]
enum PluginWrite {
    Written,
    Unchanged,
}

fn write_expo_updates_plugin(project: &Path, force: bool) -> Result<PluginWrite> {
    let path = project.join(EXPO_UPDATES_PLUGIN_PATH);
    match std::fs::read_to_string(&path) {
        Ok(text) if text == EXPO_UPDATES_PLUGIN => return Ok(PluginWrite::Unchanged),
        Ok(_) if !force => bail!(
            "{} exists and differs from golem's plugin: `--force` replaces it",
            path.display()
        ),
        _ => {}
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(&path, EXPO_UPDATES_PLUGIN)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(PluginWrite::Written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_expo_updates_plugin_is_written_once_and_kept() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join(EXPO_UPDATES_PLUGIN_PATH);
        assert_eq!(
            write_expo_updates_plugin(tmp.path(), false).expect("write"),
            PluginWrite::Written
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            EXPO_UPDATES_PLUGIN
        );
        assert_eq!(
            write_expo_updates_plugin(tmp.path(), false).expect("again"),
            PluginWrite::Unchanged
        );

        std::fs::write(&path, "// mine").expect("edit");
        let err = write_expo_updates_plugin(tmp.path(), false).expect_err("differs");
        assert!(err.to_string().contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "// mine");

        assert_eq!(
            write_expo_updates_plugin(tmp.path(), true).expect("force"),
            PluginWrite::Written
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            EXPO_UPDATES_PLUGIN
        );
    }

    #[test]
    fn test_app_e_uses_the_plugin_golem_writes() {
        assert_eq!(
            include_str!("../../test-app-e/plugins/golem-localhost-cleartext.js"),
            EXPO_UPDATES_PLUGIN,
            "run `golem install-script --expo-updates-plugin test-app-e --force`"
        );
    }

    fn flags(template: InstallFramework, app: &str, path: &str) -> InstallScriptArgs {
        InstallScriptArgs {
            template: Some(template),
            app: Some(app.into()),
            path: Some(path.into()),
            ..InstallScriptArgs::default()
        }
    }

    #[test]
    fn the_list_names_each_template_in_order() {
        let listed: Vec<InstallFramework> = FRAMEWORKS.iter().map(|(_, f)| *f).collect();
        assert_eq!(listed, InstallFramework::ALL);
        for (line, f) in FRAMEWORKS {
            assert_eq!(line.split_whitespace().next(), Some(f.label()), "{line}");
            assert_eq!(line.find('('), Some(15), "aligned: {line}");
        }
    }

    #[test]
    fn each_template_prints_as_standalone_bash_with_its_values_to_fill() {
        for framework in InstallFramework::ALL {
            let text = render_install_script(framework, &[]).expect("render");
            assert!(text.starts_with("#!/usr/bin/env bash"), "{framework:?}");
            assert!(
                !text.contains("{{>"),
                "{framework:?}: partials SHALL be spliced"
            );
            assert!(
                text.contains("{{"),
                "{framework:?}: the values to fill SHALL show"
            );
        }
    }

    #[test]
    fn with_template_the_script_is_written_without_prompts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(
            root.join("golem.toml"),
            "[[apps]]\nname = \"mobile\"\nbundle = \"com.example.x.mobile\"\n",
        )
        .expect("golem.toml");
        let app = root.join("apps/mobile");
        std::fs::create_dir_all(&app).expect("app dir");
        std::fs::write(app.join("bun.lock"), "").expect("lockfile");

        scaffold(
            &Ask::Defaults,
            &flags(InstallFramework::Expo, "mobile", "apps/mobile"),
            root,
        )
        .expect("SHALL scaffold without a terminal");

        let script = std::fs::read_to_string(root.join("scripts/install-mobile.sh"))
            .expect("the script SHALL be written");
        for line in [
            "EXPO_DIR=\"apps/mobile\"",
            "PM_RUNNER=\"bunx expo\"",
            "IOS_SCHEME=\"\"",
        ] {
            assert!(script.contains(line), "{line}");
        }
        let toml = std::fs::read_to_string(root.join("golem.toml")).expect("golem.toml");
        assert!(
            toml.contains("install_script = \"scripts/install-mobile.sh\""),
            "{toml}"
        );
    }

    /// A project with an Expo script scaffolded at `scripts/install-mobile.sh`.
    fn scaffolded() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        std::fs::write(
            root.join("golem.toml"),
            "[[apps]]\nname = \"mobile\"\nbundle = \"com.example.x.mobile\"\n",
        )
        .expect("golem.toml");
        std::fs::create_dir_all(root.join("apps/mobile")).expect("app dir");
        scaffold(
            &Ask::Defaults,
            &flags(InstallFramework::Expo, "mobile", "apps/mobile"),
            &root,
        )
        .expect("scaffold");
        (tmp, root.join("scripts/install-mobile.sh"))
    }

    /// Rewrite the script as an older golem would have rendered it.
    fn make_older(script: &Path) {
        let text = std::fs::read_to_string(script).expect("read");
        let older: String = text
            .replace("EAS_MATCH=\"${EAS_MATCH:-commit}\"\n", "")
            .lines()
            .filter(|l| !l.starts_with("# golem-install-script: "))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(script, install_stamp::stamp(&older, InstallFramework::Expo))
            .expect("write");
    }

    #[test]
    fn scaffolding_onto_an_existing_script_needs_force() {
        let (_tmp, script) = scaffolded();
        let root = script.parent().and_then(Path::parent).expect("root");
        std::fs::write(&script, "#!/bin/sh\necho mine\n").expect("write");

        let err = scaffold(
            &Ask::Defaults,
            &flags(InstallFramework::Expo, "mobile", "apps/mobile"),
            root,
        )
        .expect_err("SHALL refuse to overwrite");
        assert!(err.to_string().contains("--upgrade"), "{err}");
        assert!(std::fs::read_to_string(&script)
            .expect("read")
            .contains("echo mine"));

        let forced = InstallScriptArgs {
            force: true,
            ..flags(InstallFramework::Expo, "mobile", "apps/mobile")
        };
        scaffold(&Ask::Defaults, &forced, root).expect("--force SHALL overwrite");
        assert!(!std::fs::read_to_string(&script)
            .expect("read")
            .contains("echo mine"));
    }

    #[test]
    fn upgrade_rewrites_a_stale_script_and_keeps_its_config_block() {
        let (_tmp, script) = scaffolded();
        let root = script.parent().and_then(Path::parent).expect("root");
        make_older(&script);
        let old = std::fs::read_to_string(&script).expect("read");
        std::fs::write(
            &script,
            old.replace(
                "EXPO_DIR=\"apps/mobile\"",
                "EXPO_DIR=\"apps/mobile\"\nexport CUSTOM=1",
            ),
        )
        .expect("edit block");

        upgrade(&Ask::Defaults, "", false, None, root).expect("upgrade from golem.toml");

        let text = std::fs::read_to_string(&script).expect("read");
        assert!(
            text.contains("EAS_MATCH=\"${EAS_MATCH:-commit}\""),
            "new template"
        );
        assert!(
            text.contains("EXPO_DIR=\"apps/mobile\"\nexport CUSTOM=1"),
            "block kept"
        );
        assert_eq!(
            install_stamp::check(&text).expect("check"),
            Stamp::Current(InstallFramework::Expo)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&script)
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o755, 0o755, "SHALL stay executable");
        }
    }

    #[test]
    fn upgrade_refuses_an_edited_script_without_force() {
        let (_tmp, script) = scaffolded();
        let root = script.parent().and_then(Path::parent).expect("root");
        let edited = std::fs::read_to_string(&script)
            .expect("read")
            .replace("EAS_MATCH:-commit", "EAS_MATCH:-latest");
        std::fs::write(&script, &edited).expect("write");

        let err = upgrade(
            &Ask::Defaults,
            "scripts/install-mobile.sh",
            false,
            None,
            root,
        )
        .expect_err("SHALL refuse");
        assert!(err.to_string().contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&script).expect("read"), edited);

        upgrade(
            &Ask::Defaults,
            "scripts/install-mobile.sh",
            true,
            None,
            root,
        )
        .expect("--force");
        assert!(std::fs::read_to_string(&script)
            .expect("read")
            .contains("EAS_MATCH:-commit"));
    }

    #[test]
    fn upgrade_refuses_a_script_with_no_stamp() {
        let (_tmp, script) = scaffolded();
        let root = script.parent().and_then(Path::parent).expect("root");
        std::fs::write(&script, "#!/bin/sh\necho mine\n").expect("write");
        for force in [false, true] {
            let err = upgrade(
                &Ask::Defaults,
                "scripts/install-mobile.sh",
                force,
                None,
                root,
            )
            .expect_err("SHALL refuse");
            assert!(
                err.to_string().contains("no `golem-install-script` stamp"),
                "{err}"
            );
        }
    }

    #[test]
    fn upgrade_of_a_script_whose_stamp_was_removed_needs_force_and_its_template() {
        let (_tmp, script) = scaffolded();
        let root = script.parent().and_then(Path::parent).expect("root");
        let unstamped: String = std::fs::read_to_string(&script)
            .expect("read")
            .lines()
            .filter(|l| !l.starts_with("# golem-install-script: "))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&script, &unstamped).expect("write");
        let p = "scripts/install-mobile.sh";

        let err = upgrade(&Ask::Defaults, p, false, None, root).expect_err("needs --force");
        assert!(err.to_string().contains("--force"), "{err}");
        let err = upgrade(&Ask::Defaults, p, true, None, root).expect_err("needs --template");
        assert!(err.to_string().contains("--template"), "{err}");
        assert_eq!(std::fs::read_to_string(&script).expect("read"), unstamped);

        upgrade(&Ask::Defaults, p, true, Some(InstallFramework::Expo), root).expect("upgrade");
        let text = std::fs::read_to_string(&script).expect("read");
        assert!(text.contains("EXPO_DIR=\"apps/mobile\""), "block kept");
        assert_eq!(
            install_stamp::check(&text).expect("check"),
            Stamp::Current(InstallFramework::Expo)
        );
    }

    #[test]
    fn with_template_native_ios_needs_a_project_to_find() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let err = scaffold(
            &Ask::Defaults,
            &flags(InstallFramework::NativeIos, "app", "ios"),
            tmp.path(),
        )
        .expect_err("no project");
        assert!(err.to_string().contains("pass --path"), "{err}");
    }

    #[test]
    fn pathdiff_basic() {
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        let root = tmp.path();
        let script = root.join("scripts").join("install.sh");
        std::fs::create_dir_all(script.parent().expect("parent() SHALL succeed"))
            .expect("value SHALL be present");
        std::fs::write(&script, "").expect("write() SHALL succeed");
        let rel = pathdiff_relative(&script, root).expect("pathdiff_relative() SHALL succeed");
        assert_eq!(rel, PathBuf::from("scripts/install.sh"));
    }

    #[test]
    fn discover_xcode_projects_finds_nested() {
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("ios/MyApp.xcodeproj")).expect("value SHALL be present");
        std::fs::create_dir_all(root.join("other/Sub.xcworkspace"))
            .expect("value SHALL be present");
        std::fs::create_dir_all(root.join("node_modules/bogus.xcodeproj"))
            .expect("value SHALL be present");
        let found = discover_xcode_projects(root, 5);
        assert_eq!(found.len(), 2, "SHALL skip node_modules; got {:?}", found);
        // .xcworkspace preferred first
        assert!(found[0].to_string_lossy().ends_with(".xcworkspace"));
    }

    #[test]
    fn discover_xcode_projects_skips_internal_workspace() {
        // Every real .xcodeproj has a `project.xcworkspace` inside it.
        // That's Xcode internals and SHALL NOT be surfaced to the user.
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("ios/MyApp.xcodeproj/project.xcworkspace"))
            .expect("value SHALL be present");
        let found = discover_xcode_projects(root, 5);
        assert_eq!(
            found.len(),
            1,
            "SHALL not recurse into .xcodeproj: {:?}",
            found
        );
        assert!(found[0].to_string_lossy().ends_with("MyApp.xcodeproj"));
    }

    #[test]
    fn discover_android_roots_finds_settings_gradle_dirs() {
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        let root = tmp.path();
        // project-a has a settings.gradle → is a root
        std::fs::create_dir_all(root.join("project-a/app")).expect("value SHALL be present");
        std::fs::write(root.join("project-a/settings.gradle"), "").expect("value SHALL be present");
        std::fs::write(root.join("project-a/build.gradle"), "").expect("value SHALL be present");
        std::fs::write(root.join("project-a/app/build.gradle"), "")
            .expect("value SHALL be present");
        // project-b uses .kts
        std::fs::create_dir_all(root.join("project-b")).expect("value SHALL be present");
        std::fs::write(root.join("project-b/settings.gradle.kts"), "")
            .expect("value SHALL be present");
        let found = discover_android_roots(root, 5);
        assert_eq!(
            found,
            vec!["project-a".to_string(), "project-b".to_string()]
        );
    }

    #[test]
    fn discover_tauri_dirs_finds_parents_of_src_tauri() {
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("app-a/src-tauri")).expect("value SHALL be present");
        std::fs::create_dir_all(root.join("app-b/src-tauri")).expect("value SHALL be present");
        let found = discover_tauri_dirs(root, 5);
        assert_eq!(found, vec!["app-a".to_string(), "app-b".to_string()]);
    }

    #[test]
    fn discover_expo_dirs_finds_app_config_dirs() {
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("mobile")).expect("value SHALL be present");
        std::fs::write(root.join("mobile/app.json"), "{}").expect("value SHALL be present");
        std::fs::create_dir_all(root.join("other")).expect("value SHALL be present");
        std::fs::write(root.join("other/app.config.ts"), "").expect("value SHALL be present");
        std::fs::create_dir_all(root.join("nope")).expect("value SHALL be present");
        std::fs::write(root.join("nope/readme.md"), "").expect("value SHALL be present");
        let found = discover_expo_dirs(root, 5);
        assert_eq!(found, vec!["mobile".to_string(), "other".to_string()]);
    }

    #[test]
    fn discover_capacitor_dirs_finds_every_config_flavour() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (dir, file) in [
            ("a", "capacitor.config.ts"),
            ("b/mobile", "capacitor.config.json"),
            ("c", "capacitor.config.js"),
            ("d", "app.json"),
        ] {
            std::fs::create_dir_all(tmp.path().join(dir)).expect("mkdir");
            std::fs::write(tmp.path().join(dir).join(file), "{}").expect("write");
        }
        assert_eq!(
            discover_capacitor_dirs(tmp.path(), 5),
            vec!["a".to_string(), "b/mobile".into(), "c".into()]
        );
    }

    /// A minimal KMP layout: shared (multiplatform), app (Android app),
    /// iosApp/iosApp.xcodeproj.
    fn kmp_project(root: &Path, app_module: &str) {
        std::fs::create_dir_all(root.join("shared")).expect("mkdir");
        std::fs::create_dir_all(root.join(app_module)).expect("mkdir");
        std::fs::create_dir_all(root.join("iosApp/iosApp.xcodeproj")).expect("mkdir");
        std::fs::write(root.join("settings.gradle.kts"), "include(\":shared\")").expect("write");
        std::fs::write(
            root.join("shared/build.gradle.kts"),
            "plugins { alias(libs.plugins.kotlinMultiplatform) }",
        )
        .expect("write");
        std::fs::write(
            root.join(app_module).join("build.gradle.kts"),
            "plugins { alias(libs.plugins.androidApplication) }",
        )
        .expect("write");
    }

    #[test]
    fn discover_kmp_dirs_needs_a_multiplatform_module_and_an_xcode_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        kmp_project(&tmp.path().join("mobile"), "composeApp");
        // A plain Android project: settings.gradle.kts, but no KMP module.
        std::fs::create_dir_all(tmp.path().join("android/app")).expect("mkdir");
        std::fs::write(tmp.path().join("android/settings.gradle.kts"), "").expect("write");
        assert_eq!(discover_kmp_dirs(tmp.path(), 5), vec!["mobile".to_string()]);
    }

    #[test]
    fn kmp_detection_finds_the_android_module_and_the_xcode_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        kmp_project(tmp.path(), "androidApp");
        assert_eq!(
            detect_kmp_android_module(tmp.path()).as_deref(),
            Some("androidApp")
        );
        assert_eq!(detect_kmp_ios_dir(tmp.path()).as_deref(), Some("iosApp"));
    }

    #[test]
    fn discover_nativescript_dirs_finds_config_or_core_dependency() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for dir in ["a", "b", "c", "a/node_modules/x"] {
            std::fs::create_dir_all(tmp.path().join(dir)).expect("mkdir");
        }
        std::fs::write(tmp.path().join("a/nativescript.config.ts"), "").expect("write");
        std::fs::write(
            tmp.path().join("b/package.json"),
            r#"{ "dependencies": { "@nativescript/core": "~9.1.0" } }"#,
        )
        .expect("write");
        std::fs::write(
            tmp.path().join("c/package.json"),
            r#"{ "dependencies": {} }"#,
        )
        .expect("write");
        std::fs::write(
            tmp.path().join("a/node_modules/x/package.json"),
            r#"{ "dependencies": { "@nativescript/core": "*" } }"#,
        )
        .expect("write");
        assert_eq!(
            discover_nativescript_dirs(tmp.path(), 5),
            vec!["a".to_string(), "b".into()]
        );
    }

    #[test]
    fn discover_flutter_dirs_needs_a_flutter_sdk_dependency() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for dir in ["app", "dart_pkg", "app/ios/.symlinks/plugins/p"] {
            std::fs::create_dir_all(tmp.path().join(dir)).expect("mkdir");
        }
        let flutter_pubspec = "name: x\ndependencies:\n  flutter:\n    sdk: flutter\n";
        std::fs::write(tmp.path().join("app/pubspec.yaml"), flutter_pubspec).expect("write");
        std::fs::write(
            tmp.path().join("dart_pkg/pubspec.yaml"),
            "name: y\ndependencies:\n  path: ^1.9.0\n",
        )
        .expect("write");
        // A plugin symlinked under a hidden dir is a dependency, not an app.
        std::fs::write(
            tmp.path().join("app/ios/.symlinks/plugins/p/pubspec.yaml"),
            flutter_pubspec,
        )
        .expect("write");
        assert_eq!(
            discover_flutter_dirs(tmp.path(), 5),
            vec!["app".to_string()]
        );
    }

    #[test]
    fn default_flutter_cmd_uses_fvm_when_the_project_pins_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(default_flutter_cmd(tmp.path()), "flutter");
        std::fs::write(tmp.path().join(".fvmrc"), r#"{ "flutter": "3.35.0" }"#).expect("write");
        assert_eq!(default_flutter_cmd(tmp.path()), "fvm flutter");
    }

    #[test]
    fn default_ns_cmd_prefers_the_pinned_cli() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{ "devDependencies": { "nativescript": "~9.1.2" } }"#,
        )
        .expect("write");
        assert_eq!(default_ns_cmd(tmp.path(), "pnpm ns"), "pnpm ns");
        std::fs::write(tmp.path().join("package.json"), r#"{}"#).expect("write");
        assert_eq!(default_ns_cmd(tmp.path(), "pnpm ns"), "ns");
    }

    #[test]
    fn detect_capacitor_web_dir_reads_json_and_literal_ts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("capacitor.config.json"),
            r#"{ "appId": "x", "webDir": "www" }"#,
        )
        .expect("write");
        assert_eq!(detect_capacitor_web_dir(tmp.path()).as_deref(), Some("www"));

        let ts = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            ts.path().join("capacitor.config.ts"),
            "const config: CapacitorConfig = {\n  appId: 'x',\n  webDir: 'dist',\n};",
        )
        .expect("write");
        assert_eq!(detect_capacitor_web_dir(ts.path()).as_deref(), Some("dist"));
    }

    #[test]
    fn detect_capacitor_web_dir_moves_past_a_config_without_one() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("capacitor.config.json"),
            r#"{ "appId": "x" }"#,
        )
        .expect("write");
        std::fs::write(
            tmp.path().join("capacitor.config.ts"),
            "export default { webDir: \"build\" };",
        )
        .expect("write");
        assert_eq!(
            detect_capacitor_web_dir(tmp.path()).as_deref(),
            Some("build")
        );
        let empty = tempfile::tempdir().expect("tempdir");
        assert_eq!(detect_capacitor_web_dir(empty.path()), None);
    }

    #[test]
    fn default_web_build_follows_the_build_script() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{ "scripts": { "build": "vite build" } }"#,
        )
        .expect("write");
        assert_eq!(default_web_build(tmp.path(), "pnpm run"), "pnpm run build");
        std::fs::write(tmp.path().join("package.json"), r#"{ "scripts": {} }"#).expect("write");
        assert_eq!(default_web_build(tmp.path(), "npm run"), "");
    }

    #[test]
    fn detect_package_manager_prefers_lockfile() {
        let items = [
            ("npx tauri", "npm"),
            ("yarn tauri", "yarn"),
            ("pnpm tauri", "pnpm"),
            ("bun tauri", "bun"),
            ("cargo tauri", "cargo"),
        ];

        // no lockfile → npx default
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        assert_eq!(detect_package_manager(tmp.path(), &items), 0);

        // yarn.lock → yarn
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        std::fs::write(tmp.path().join("yarn.lock"), "").expect("value SHALL be present");
        assert_eq!(detect_package_manager(tmp.path(), &items), 1);

        // pnpm-lock.yaml → pnpm
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        std::fs::write(tmp.path().join("pnpm-lock.yaml"), "").expect("value SHALL be present");
        assert_eq!(detect_package_manager(tmp.path(), &items), 2);

        // bun.lockb → bun
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        std::fs::write(tmp.path().join("bun.lockb"), "").expect("value SHALL be present");
        assert_eq!(detect_package_manager(tmp.path(), &items), 3);

        // parent dir lockfile is checked (tauri subdir case)
        let tmp = tempfile::tempdir().expect("tempdir() SHALL succeed");
        let sub = tmp.path().join("app");
        std::fs::create_dir(&sub).expect("create_dir() SHALL succeed");
        std::fs::write(tmp.path().join("pnpm-lock.yaml"), "").expect("value SHALL be present");
        assert_eq!(detect_package_manager(&sub, &items), 2);
    }

    #[test]
    fn sanitize_app_name_for_path_basic() {
        assert_eq!(sanitize_app_name_for_path("myapp"), "myapp");
        assert_eq!(sanitize_app_name_for_path("my-app_2"), "my-app_2");
        assert_eq!(sanitize_app_name_for_path("my app!"), "my-app-");
    }

    // 1. Empty name sanitizes to empty; non-ASCII alphanumerics are kept
    //    (char::is_alphanumeric is Unicode-aware), other symbols become '-'.
    #[test]
    fn sanitize_app_name_for_path_edge_cases() {
        assert_eq!(sanitize_app_name_for_path(""), "", "empty SHALL stay empty");
        assert_eq!(
            sanitize_app_name_for_path("café9"),
            "café9",
            "unicode alphanumerics SHALL be preserved"
        );
        assert_eq!(
            sanitize_app_name_for_path("a/b\\c.d"),
            "a-b-c-d",
            "path separators and dots SHALL become dashes"
        );
        assert_eq!(
            sanitize_app_name_for_path("!@#"),
            "---",
            "all-symbol input SHALL map each char to a dash"
        );
    }

    // 2. Identical path and base resolve to "." rather than an empty path.
    #[test]
    fn pathdiff_identical_is_dot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let rel = pathdiff_relative(root, root).expect("relative");
        assert_eq!(rel, PathBuf::from("."), "same path SHALL yield \".\"");
    }

    // 3. A sibling directory must be reached by going up then down ("../sibling").
    #[test]
    fn pathdiff_sibling_uses_parent_traversal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let a = root.join("a");
        let b = root.join("b");
        std::fs::create_dir_all(&a).expect("mkdir a");
        std::fs::create_dir_all(&b).expect("mkdir b");
        let rel = pathdiff_relative(&b, &a).expect("relative");
        assert_eq!(
            rel,
            PathBuf::from("../b"),
            "sibling SHALL traverse up then into target"
        );
    }

    // 4. A base nested below the target yields one ".." per extra base level.
    #[test]
    fn pathdiff_base_below_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let deep = root.join("x").join("y");
        std::fs::create_dir_all(&deep).expect("mkdir deep");
        let rel = pathdiff_relative(root, &deep).expect("relative");
        assert_eq!(
            rel,
            PathBuf::from("../.."),
            "ascending two levels SHALL produce two parent hops"
        );
    }

    // 5. No matching project/workspace anywhere returns an empty Vec.
    #[test]
    fn discover_xcode_projects_empty_when_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
        let found = discover_xcode_projects(tmp.path(), 5);
        assert!(
            found.is_empty(),
            "no xcode artifacts SHALL yield empty: {found:?}"
        );
    }

    // 6. When two .xcodeproj exist they are ordered alphabetically by path
    //    (workspace-preference tie-breaker falls through to path compare).
    #[test]
    fn discover_xcode_projects_sorts_alphabetically_within_type() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("zeta/Z.xcodeproj")).expect("mkdir z");
        std::fs::create_dir_all(root.join("alpha/A.xcodeproj")).expect("mkdir a");
        let found = discover_xcode_projects(root, 5);
        assert_eq!(found.len(), 2);
        assert!(
            found[0].to_string_lossy().contains("alpha"),
            "alphabetical order SHALL place alpha first: {found:?}"
        );
    }

    // 7. A settings.gradle at the search root itself surfaces as "." (empty
    //    relative path is normalized to dot).
    #[test]
    fn discover_android_roots_root_itself_is_dot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle"), "").expect("write");
        let found = discover_android_roots(root, 5);
        assert_eq!(found, vec![".".to_string()], "root gradle SHALL be \".\"");
    }

    // 8. Both settings.gradle and settings.gradle.kts in the same dir dedupe
    //    to a single entry for that directory.
    #[test]
    fn discover_android_roots_dedupes_same_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("proj")).expect("mkdir");
        std::fs::write(root.join("proj/settings.gradle"), "").expect("write");
        std::fs::write(root.join("proj/settings.gradle.kts"), "").expect("write");
        let found = discover_android_roots(root, 5);
        assert_eq!(found, vec!["proj".to_string()], "same dir SHALL dedupe");
    }

    // 9. A file (not directory) named src-tauri is ignored — only directories
    //    count, per the predicate's is_dir() guard.
    #[test]
    fn discover_tauri_dirs_ignores_file_named_src_tauri() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("src-tauri"), "").expect("write file");
        let found = discover_tauri_dirs(root, 5);
        assert!(
            found.is_empty(),
            "file named src-tauri SHALL be ignored: {found:?}"
        );
    }

    // 10. A src-tauri directly under the search root surfaces its parent as ".".
    #[test]
    fn discover_tauri_dirs_root_parent_is_dot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src-tauri")).expect("mkdir");
        let found = discover_tauri_dirs(root, 5);
        assert_eq!(
            found,
            vec![".".to_string()],
            "root src-tauri parent SHALL be \".\""
        );
    }

    // 11. bun is detected ahead of all others when bun.lock(b) co-exists with
    //    a pnpm/yarn/npm lockfile in the same dir (check order is bun-first).
    #[test]
    fn detect_package_manager_bun_wins_over_others() {
        let items = [
            ("npx tauri", "npm"),
            ("yarn tauri", "yarn"),
            ("pnpm tauri", "pnpm"),
            ("bun tauri", "bun"),
            ("cargo tauri", "cargo"),
        ];
        let tmp = tempfile::tempdir().expect("tempdir");
        let d = tmp.path();
        std::fs::write(d.join("bun.lock"), "").expect("write");
        std::fs::write(d.join("pnpm-lock.yaml"), "").expect("write");
        std::fs::write(d.join("yarn.lock"), "").expect("write");
        std::fs::write(d.join("package-lock.json"), "").expect("write");
        assert_eq!(
            detect_package_manager(d, &items),
            3,
            "bun SHALL take priority"
        );
    }

    // 12. package-lock.json (npm) and bare package.json both fall back to npx.
    #[test]
    fn detect_package_manager_npm_lockfiles() {
        let items = [
            ("npx tauri", "npm"),
            ("yarn tauri", "yarn"),
            ("pnpm tauri", "pnpm"),
            ("bun tauri", "bun"),
            ("cargo tauri", "cargo"),
        ];
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("package-lock.json"), "").expect("write");
        assert_eq!(
            detect_package_manager(tmp.path(), &items),
            0,
            "package-lock SHALL pick npx"
        );

        let tmp2 = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp2.path().join("package.json"), "{}").expect("write");
        assert_eq!(
            detect_package_manager(tmp2.path(), &items),
            0,
            "package.json SHALL pick npx"
        );
    }

    // 13. The dir's own lockfile takes precedence over a parent dir lockfile
    //    (candidates are scanned dir-first, parent-second).
    #[test]
    fn detect_package_manager_own_dir_beats_parent() {
        let items = [
            ("npx tauri", "npm"),
            ("yarn tauri", "yarn"),
            ("pnpm tauri", "pnpm"),
            ("bun tauri", "bun"),
            ("cargo tauri", "cargo"),
        ];
        let tmp = tempfile::tempdir().expect("tempdir");
        let sub = tmp.path().join("app");
        std::fs::create_dir(&sub).expect("mkdir");
        std::fs::write(sub.join("yarn.lock"), "").expect("write child");
        std::fs::write(tmp.path().join("pnpm-lock.yaml"), "").expect("write parent");
        assert_eq!(
            detect_package_manager(&sub, &items),
            1,
            "own-dir lockfile SHALL win"
        );
    }

    const PM_ITEMS: [(&str, &str); 4] = [
        ("npx expo", "npm"),
        ("yarn expo", "yarn"),
        ("pnpm expo", "pnpm"),
        ("bunx expo", "bun"),
    ];

    /// A repo at `<tmp>/repo` with an app at `apps/mobile` that has a
    /// package.json and no lockfile of its own.
    fn workspace(tmp: &Path) -> (PathBuf, PathBuf) {
        let root = tmp.join("repo");
        let app = root.join("apps/mobile");
        std::fs::create_dir_all(root.join(".git")).expect("repo");
        std::fs::create_dir_all(&app).expect("app");
        std::fs::write(app.join("package.json"), "{}").expect("package.json");
        (root, app)
    }

    #[test]
    fn detect_package_manager_finds_the_lockfile_at_the_repo_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, app) = workspace(tmp.path());
        std::fs::write(root.join("bun.lock"), "").expect("lockfile");
        assert_eq!(detect_package_manager(&app, &PM_ITEMS), 3);
    }

    #[test]
    fn detect_package_manager_prefers_the_nearest_lockfile() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, app) = workspace(tmp.path());
        std::fs::write(root.join("bun.lock"), "").expect("root lockfile");
        std::fs::write(app.join("yarn.lock"), "").expect("app lockfile");
        assert_eq!(detect_package_manager(&app, &PM_ITEMS), 1);
    }

    #[test]
    fn detect_package_manager_stops_at_the_repo_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (_, app) = workspace(tmp.path());
        std::fs::write(tmp.path().join("bun.lock"), "").expect("lockfile above the repo");
        assert_eq!(detect_package_manager(&app, &PM_ITEMS), 0);
    }

    #[test]
    fn expo_bundle_id_reads_app_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app_json = tmp.path().join("app.json");
        let cases = [
            (
                r#"{"expo":{"ios":{"bundleIdentifier":"com.example.app"},"android":{"package":"com.example.app"}}}"#,
                Some("com.example.app"),
            ),
            (
                r#"{"expo":{"android":{"package":"com.example.app"}}}"#,
                Some("com.example.app"),
            ),
            (
                r#"{"ios":{"bundleIdentifier":"com.example.app"}}"#,
                Some("com.example.app"),
            ),
            (r#"{"expo":{"name":"ClientApp"}}"#, None),
        ];
        for (json, want) in cases {
            std::fs::write(&app_json, json).expect("app.json");
            assert_eq!(expo_bundle_id(tmp.path()), want.map(Into::into), "{json}");
        }
        std::fs::write(
            &app_json,
            r#"{"expo":{"ios":{"bundleIdentifier":"com.example.ios"},"android":{"package":"com.example.android"}}}"#,
        )
        .expect("app.json");
        assert_eq!(
            expo_bundle_id(tmp.path()),
            Some(golem_parser::BundleId::PerPlatform {
                ios: Some("com.example.ios".into()),
                android: Some("com.example.android".into()),
            }),
            "ids that differ SHALL make a table"
        );
        std::fs::remove_file(&app_json).expect("rm");
        assert_eq!(expo_bundle_id(tmp.path()), None, "no app.json");
    }

    #[test]
    fn expo_in_a_workspace_takes_its_bundle_and_package_manager_from_the_project() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, app) = workspace(tmp.path());
        crate::scaffold::init_project(&root).expect("init");
        std::fs::write(root.join("bun.lock"), "").expect("lockfile");
        std::fs::write(
            app.join("app.json"),
            r#"{"expo":{"name":"ClientApp","ios":{"bundleIdentifier":"com.example.app"}}}"#,
        )
        .expect("app.json");

        scaffold(
            &Ask::Defaults,
            &flags(InstallFramework::Expo, "mobile", "apps/mobile"),
            &root,
        )
        .expect("SHALL scaffold without a terminal");

        let script = std::fs::read_to_string(root.join("scripts/install-mobile.sh"))
            .expect("the script SHALL be written");
        for line in [
            "PM_RUNNER=\"bunx expo\"",
            "PM_INSTALL=\"bun install\"",
            "IOS_SCHEME=\"\"",
        ] {
            assert!(script.contains(line), "{line}");
        }
        let toml = std::fs::read_to_string(root.join("golem.toml")).expect("golem.toml");
        assert!(toml.contains("bundle = \"com.example.app\""), "{toml}");
    }

    // 14. walk_for honours its depth budget: at depth 1 only direct children
    //    are examined, so a nested match is not found.
    #[test]
    fn walk_for_respects_depth_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("nested")).expect("mkdir");
        std::fs::write(root.join("nested/target.txt"), "").expect("write");
        let mut found = Vec::new();
        walk_for(
            root,
            1,
            &mut |p| p.file_name().and_then(|n| n.to_str()) == Some("target.txt"),
            &mut found,
        );
        assert!(
            found.is_empty(),
            "depth 1 SHALL not reach a grandchild: {found:?}"
        );

        let mut found2 = Vec::new();
        walk_for(
            root,
            5,
            &mut |p| p.file_name().and_then(|n| n.to_str()) == Some("target.txt"),
            &mut found2,
        );
        assert_eq!(found2.len(), 1, "deeper budget SHALL reach the match");
    }

    // 15. walk_for skips dot-prefixed entries (hidden dirs/files) entirely.
    #[test]
    fn walk_for_skips_hidden_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".hidden")).expect("mkdir");
        std::fs::write(root.join(".hidden/marker"), "").expect("write nested");
        std::fs::write(root.join(".secret"), "").expect("write hidden file");
        let mut found = Vec::new();
        walk_for(root, 5, &mut |_p| true, &mut found);
        assert!(
            found.iter().all(|p| {
                let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                !n.starts_with('.')
            }),
            "hidden entries SHALL be skipped: {found:?}"
        );
    }

    // 16. walk_for returns silently when handed a path that is not a readable
    //    directory (read_dir error branch).
    #[test]
    fn walk_for_nonexistent_dir_is_noop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("does-not-exist");
        let mut found = Vec::new();
        walk_for(&missing, 5, &mut |_p| true, &mut found);
        assert!(found.is_empty(), "missing dir SHALL produce no matches");
    }

    // 17. parse_xcode_schemes reads names under the `Schemes:` header and stops
    //    at the first blank line that follows them.
    #[test]
    fn parse_xcode_schemes_extracts_block() {
        let text = "Information about project \"MyApp\":\n    \
                    Targets:\n        MyApp\n\n    \
                    Schemes:\n        MyApp\n        MyAppTests\n\n";
        let schemes = parse_xcode_schemes(text);
        assert_eq!(
            schemes,
            vec!["MyApp".to_string(), "MyAppTests".to_string()],
            "SHALL collect scheme names until the terminating blank line"
        );
    }

    // 18. No `Schemes:` header anywhere yields an empty Vec.
    #[test]
    fn parse_xcode_schemes_no_header_is_empty() {
        let text = "Information about workspace:\n    Targets:\n        App\n";
        assert!(
            parse_xcode_schemes(text).is_empty(),
            "absence of Schemes header SHALL yield no schemes"
        );
    }

    // 19. Empty input yields no schemes.
    #[test]
    fn parse_xcode_schemes_empty_input() {
        assert!(
            parse_xcode_schemes("").is_empty(),
            "empty text SHALL yield no schemes"
        );
    }

    // 20. A Schemes header with no following blank line (EOF instead) still
    //    terminates cleanly with whatever was collected.
    #[test]
    fn parse_xcode_schemes_header_at_eof() {
        let text = "Schemes:\n        OnlyOne";
        assert_eq!(
            parse_xcode_schemes(text),
            vec!["OnlyOne".to_string()],
            "trailing scheme without blank line SHALL still be collected"
        );
    }

    // 21. default_output_path embeds the platform for native frameworks and a
    //    bare filename for Tauri, slugging the app name in all cases.
    #[test]
    fn default_output_path_per_framework() {
        assert_eq!(
            default_output_path(InstallFramework::NativeIos, "My App"),
            "scripts/install-My-App-ios.sh",
            "iOS default SHALL embed -ios and slug the name"
        );
        assert_eq!(
            default_output_path(InstallFramework::NativeAndroid, "My App"),
            "scripts/install-My-App-android.sh",
            "Android default SHALL embed -android"
        );
        assert_eq!(
            default_output_path(InstallFramework::Tauri, "My App"),
            "scripts/install-My-App.sh",
            "Tauri default SHALL omit a platform suffix"
        );
        assert_eq!(
            default_output_path(InstallFramework::Expo, "My App"),
            "scripts/install-My-App.sh",
            "Expo default SHALL omit a platform suffix (cross-platform script)"
        );
    }

    // 22. platform_key_for maps native frameworks to their platform and Tauri
    //    to None (cross-platform).
    #[test]
    fn platform_key_for_maps_frameworks() {
        assert_eq!(platform_key_for(InstallFramework::NativeIos), Some("ios"));
        assert_eq!(
            platform_key_for(InstallFramework::NativeAndroid),
            Some("android")
        );
        assert_eq!(
            platform_key_for(InstallFramework::Tauri),
            None,
            "Tauri SHALL have no platform key"
        );
        assert_eq!(
            platform_key_for(InstallFramework::Expo),
            None,
            "Expo SHALL have no platform key (one cross-platform script)"
        );
    }

    // 23. install_script_snippet emits an inline table for native frameworks
    //    and a bare string for cross-platform ones.
    #[test]
    fn install_script_snippet_per_framework() {
        assert_eq!(
            install_script_snippet(InstallFramework::NativeIos, "scripts/install-app-ios.sh"),
            "install_script = { ios = \"scripts/install-app-ios.sh\" }",
            "iOS SHALL emit an ios-keyed inline table"
        );
        assert_eq!(
            install_script_snippet(InstallFramework::NativeAndroid, "scripts/x.sh"),
            "install_script = { android = \"scripts/x.sh\" }",
            "Android SHALL emit an android-keyed inline table"
        );
        assert_eq!(
            install_script_snippet(InstallFramework::Tauri, "scripts/install-app.sh"),
            "install_script = \"scripts/install-app.sh\"",
            "Tauri SHALL emit a bare install_script string"
        );
        assert_eq!(
            install_script_snippet(InstallFramework::Expo, "scripts/install-app.sh"),
            "install_script = \"scripts/install-app.sh\"",
            "Expo SHALL emit a bare install_script string"
        );
    }
}
