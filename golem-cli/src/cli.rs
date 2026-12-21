use clap::{Parser, Subcommand};
use std::path::PathBuf;

// These clap structs are the source of truth for docs/cli-reference.md. When you add,
// remove, or rename a command or flag, update that doc to match.

#[derive(Parser, Debug)]
#[command(name = "golem", version, about = "Mobile UI testing framework")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

// allow: top-level CLI dispatch enum, constructed once at startup; boxing the
// largest variant would complicate the clap derive for no runtime benefit.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run test flows
    Run(RunArgs),
    /// Check that flows parse and validate, without a device: for CI
    Check(CheckArgs),
    /// Show the UI element tree from a running companion
    Tree(TreeArgs),
    /// Show what a selector matches on a device, without acting:
    /// `golem probe '{ on_text = "OK" }'`
    Probe(ProbeArgs),
    /// Run an MCP server over stdio, so an LLM client can drive a device
    Mcp(McpArgs),
    /// Show or change your golem settings in ~/.golem/config.toml: what an
    /// LLM may run through `golem mcp`, and whether sessions show windows
    Config(ConfigArgs),
    /// A device session that stays open between commands, held by the daemon
    Session(SessionArgs),
    /// List available devices
    Devices,
    /// Initialize a new project
    Init,
    /// Create a new flow template
    Create(CreateArgs),
    /// Scaffold an app install script (interactive; `--list` names the templates, `--print <framework>` writes one)
    InstallScript(InstallScriptArgs),
    /// List the runs kept in .golem/results/, newest first
    Results(ResultsArgs),
    /// Show runs in a browser: print each run's URL and keep the daemon
    /// serving them. With no RUN, list the runs with their URLs
    Serve(ServeArgs),
    /// Inspect the persistent install cache
    Cache(CacheArgs),
    /// Read the embedded audit out of an annotated a11y screenshot: list the
    /// findings and print the command to replay that run.
    A11yExtract(A11yExtractArgs),
    /// Diagnose the environment. Default (runtime) checks what's needed to
    /// *drive* a device (device CLIs, available devices, embedded companions,
    /// writable state dir). `--build` checks what's needed to *build* golem from
    /// source (Rust, Xcode, JDK + Android SDK). Pass both for everything.
    Doctor(DoctorArgs),
    /// Run the orchestrator daemon. A client starts it when none answers on
    /// the socket; it exits after a grace period with no client.
    #[command(hide = true)]
    Daemon(DaemonArgs),
}

#[derive(clap::Args, Debug)]
pub struct DaemonArgs {
    /// Seconds with no client connected before the daemon exits.
    #[arg(long, hide = true)]
    pub idle_secs: Option<u64>,
}

#[derive(clap::Args, Debug)]
pub struct DoctorArgs {
    /// Check build-from-source prerequisites (Rust, Xcode, JDK + Android SDK).
    #[arg(long)]
    pub build: bool,
    /// Check runtime prerequisites (the default). Combine with `--build` to
    /// check everything.
    #[arg(long)]
    pub runtime: bool,
}

#[derive(clap::Args, Debug)]
pub struct A11yExtractArgs {
    /// Path to an annotated a11y screenshot PNG (`*_a11y.png`).
    pub png: PathBuf,

    /// Print the raw embedded `Golem-Audit` JSON instead of the human report.
    #[arg(long)]
    pub json: bool,
}

#[derive(clap::Args, Debug)]
pub struct ResultsArgs {
    /// Print only the newest run's folder, passing over sessions:
    /// `cd "$(golem results --latest)"`
    #[arg(long, conflicts_with = "json")]
    pub latest: bool,

    /// Print the list as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(clap::Args, Debug)]
pub struct ServeArgs {
    /// A run: its id as `golem results` lists it, a unique prefix of one, or
    /// the folder of an `--output-dir` run
    #[arg(value_name = "RUN", conflicts_with = "latest")]
    pub runs: Vec<String>,

    /// Serve the newest run in .golem/results/, passing over sessions
    #[arg(long)]
    pub latest: bool,

    /// Stop serving after this many seconds with no browser tab showing a
    /// run
    #[arg(long, value_name = "SECS", default_value_t = 1800)]
    pub idle_timeout: u64,

    /// Print the URLs and return; the daemon serves the runs on until no tab
    /// has shown one for the idle timeout
    #[arg(long)]
    pub detach: bool,
}

#[derive(clap::Args, Debug)]
pub struct CacheArgs {
    #[command(subcommand)]
    pub command: CacheCommands,
}

#[derive(Subcommand, Debug)]
pub enum CacheCommands {
    /// Show entry count, status breakdown, and recency stats
    Info,

    /// Delete the install cache (`.golem/install-cache.json`)
    Clear,
}

#[derive(clap::Args, Debug)]
pub struct ProbeArgs {
    /// The selector, as one TOML inline table: `{ on_text = "OK" }`. A whole
    /// step works too; its `action` is ignored
    pub selector: String,

    /// Poll for up to this many milliseconds while nothing visible matches
    #[arg(long, default_value_t = 0)]
    pub timeout: u64,

    /// Consider only devices with this OS, as a flow's `os`: ios, android,
    /// ios:26, ios:26+ or ios:latest
    #[arg(long)]
    pub os: Option<String>,

    /// The device: a UDID or serial, a name, or part of either
    #[arg(long)]
    pub device: Option<String>,

    /// The bundle ID of the app
    #[arg(long, conflicts_with = "app")]
    pub bundle: Option<String>,

    /// The app, by its name in the golem.toml [[apps]] registry
    #[arg(long)]
    pub app: Option<String>,

    /// Output format
    #[arg(long, value_enum, default_value_t = TreeOutput::Toon)]
    pub output: TreeOutput,
}

#[derive(clap::Args, Debug)]
pub struct McpArgs {
    /// The project directory that holds golem.toml (default: search up from
    /// the working directory)
    #[arg(long)]
    pub project: Option<std::path::PathBuf>,

    /// Seconds a tool waits for its operation before it answers `pending`.
    /// Without it, golem picks a value below the connecting client's own
    /// limit for one call, or 45 for a client it does not know
    #[arg(long)]
    pub soft_timeout: Option<u64>,

    /// Print the config block that adds this server to an MCP client
    /// (claude, codex, desktop, opencode, gemini, copilot, goose, zed or
    /// continue), then exit
    #[arg(long, value_enum)]
    pub print_config: Option<crate::mcp::Client>,

    /// Print the server instructions as an Agent Skill (SKILL.md), for a
    /// client that does not pass server instructions to the model, then exit
    #[arg(long, conflicts_with = "print_config")]
    pub print_skill: bool,

    /// Print the server instructions as plain text, for AGENTS.md or a
    /// client's rules file, then exit
    #[arg(long, conflicts_with_all = ["print_config", "print_skill"])]
    pub print_instructions: bool,

    /// Open sessions on the device-free stub driver (debug builds; tests)
    #[arg(long, hide = true)]
    pub stub_session: bool,

    /// Deny an action class (such as shell or http) or one action, for
    /// this server. Repeat it for more. It can only make the policy
    /// stricter
    #[arg(long, value_name = "CLASS|ACTION")]
    pub deny: Vec<String>,

    /// Ask the user before an action class or one action runs, for this
    /// server. It can only make the policy stricter
    #[arg(long, value_name = "CLASS|ACTION")]
    pub ask: Vec<String>,
}

#[derive(clap::Args, Debug, Default)]
pub struct InstallScriptArgs {
    /// List the frameworks that have a template, and exit.
    #[arg(long, conflicts_with_all = ["print", "template", "app", "path"])]
    pub list: bool,
    /// Write the framework's template to stdout, with each `{{VALUE}}` to
    /// fill in, and exit.
    #[arg(long, value_name = "FRAMEWORK", conflicts_with_all = ["template", "app", "path"])]
    pub print: Option<crate::scaffold::InstallFramework>,
    /// Use this framework's template without prompts: each value not given
    /// by a flag is its prompt's default. With `--upgrade --force`, the
    /// template of a script whose stamp line was removed.
    #[arg(long, value_name = "FRAMEWORK")]
    pub template: Option<crate::scaffold::InstallFramework>,
    /// The app's name in `[[apps]]` (default "app").
    #[arg(long, requires = "template")]
    pub app: Option<String>,
    /// The app's project directory (for native-ios: the .xcodeproj or
    /// .xcworkspace, or a directory with one).
    #[arg(long, requires = "template")]
    pub path: Option<String>,
    /// Rewrite an install script from this golem's template, keeping the
    /// lines between its `golem:config` markers. With no PATH, every
    /// `install_script` in golem.toml.
    #[arg(
        long,
        value_name = "PATH",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with_all = ["list", "print", "app", "path"]
    )]
    pub upgrade: Option<String>,
    /// Write the Expo config plugin that lets an Android release build
    /// fetch updates from golem over plain HTTP to localhost, to
    /// DIR/plugins/golem-localhost-cleartext.js (DIR defaults to ".").
    #[arg(
        long,
        value_name = "DIR",
        num_args = 0..=1,
        default_missing_value = ".",
        conflicts_with_all = ["list", "print", "template", "app", "path", "upgrade"]
    )]
    pub expo_updates_plugin: Option<String>,
    /// Replace a script that was changed outside its config block, or
    /// overwrite an existing file when scaffolding or writing the Expo
    /// updates plugin.
    #[arg(long, conflicts_with_all = ["list", "print"])]
    pub force: bool,
}

#[derive(clap::Args, Debug)]
pub struct ConfigArgs {
    /// With no command, change the MCP policy interactively
    #[command(subcommand)]
    pub command: Option<ConfigCommand>,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    /// Print the settings that apply in this project
    Show,
    /// What an LLM may run through `golem mcp`
    Mcp {
        #[command(subcommand)]
        command: McpPolicyCommand,
    },
    /// Show the device and the browser of each session_open in windows (on)
    /// or run them hidden (off, the default)
    Headed {
        /// on or off
        state: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum McpPolicyCommand {
    /// Set an action class or one action to allow, ask or deny. Making the
    /// policy looser needs a terminal
    Set {
        /// An action class (read, device, device-data, browser,
        /// browser-secrets, http, email, script, shell) or an action
        name: String,
        /// allow, ask or deny
        mode: String,
    },
}

#[derive(clap::Args, Debug)]
pub struct SessionArgs {
    #[command(subcommand)]
    pub command: SessionCommands,
}

/// The session's name, shared by every `golem session` command.
#[derive(clap::Args, Debug, Clone)]
pub struct SessionName {
    /// The session's name
    #[arg(long, default_value = "default")]
    pub name: String,
}

#[derive(Subcommand, Debug)]
pub enum SessionCommands {
    /// Open a session on one device and app
    Start(SessionStartArgs),
    /// Run one step in the session: `golem session do '{ action = "tap", on_text = "OK" }'`
    Do(SessionDoArgs),
    /// Show what a selector matches, without acting
    Probe(SessionProbeArgs),
    /// Print the visible tree
    Tree(SessionTreeArgs),
    /// Save the screen as a PNG
    Screenshot(SessionScreenshotArgs),
    /// Print the app's device log, crash lines first
    Logs(SessionLogsArgs),
    /// Check the steps that passed as a flow, then write them to a .test.toml
    Export(SessionExportArgs),
    /// Close the session and release its device
    Stop(SessionStopArgs),
    /// List the open sessions
    List,
}

#[derive(clap::Args, Debug)]
pub struct SessionStartArgs {
    #[command(flatten)]
    pub name: SessionName,

    /// The OS, as a flow's `os`: ios, android, ios:26, ios:26+ or ios:latest
    #[arg(long)]
    pub os: Option<String>,

    /// The form factor, as a flow's `type`: phone or tablet
    #[arg(long = "type", value_name = "TYPE")]
    pub device_type: Option<String>,

    /// The device: a UDID or serial, a name, or part of either
    #[arg(long)]
    pub device: Option<String>,

    /// Use only a device that is already running: never boot one
    #[arg(long)]
    pub no_boot: bool,

    /// Show the device and the browser in windows. An emulator that is
    /// already running without one stays hidden
    #[arg(long)]
    pub headed: bool,

    /// The bundle ID of the app
    #[arg(long, conflicts_with = "app")]
    pub bundle: Option<String>,

    /// The app, by its name in the golem.toml [[apps]] registry
    #[arg(long)]
    pub app: Option<String>,

    /// The app's [[apps]] entry with this profile, as `golem run --profile`;
    /// without it, the entry with no profile. With --flow, for the flow's apps
    #[arg(long)]
    pub profile: Option<String>,

    /// Run this flow first, as `golem run` would, and open the session where it stops
    #[arg(long)]
    pub flow: Option<std::path::PathBuf>,

    /// With --flow: stop before this step, as `block` or `block:step`
    #[arg(long, requires = "flow")]
    pub stop_at: Option<String>,

    /// With --flow: open the session at a failed step instead of ending
    #[arg(long, requires = "flow")]
    pub break_on_failure: bool,

    /// With --flow: never run the flow's [[teardown]]
    #[arg(long, requires = "flow")]
    pub no_teardown: bool,

    /// With --flow: a flow variable, as KEY=VALUE (repeatable)
    #[arg(long = "var", value_name = "KEY=VALUE", requires = "flow")]
    pub vars: Vec<String>,

    /// Close the session after this many seconds with no command
    #[arg(long, default_value_t = 1800)]
    pub idle_timeout: u64,

    /// Run the app's install_script: auto installs it only when it is not
    /// on the device; always rebuilds a build older than the working tree;
    /// never uses the device as it is
    #[arg(long, value_parser = ["auto", "always", "never"], default_value = "auto")]
    pub install: String,

    /// Open the session on the device-free stub driver (debug builds; tests)
    #[arg(long, hide = true)]
    pub stub: bool,
}

#[derive(clap::Args, Debug)]
pub struct SessionDoArgs {
    /// The step, as one TOML inline table
    pub step: String,

    #[command(flatten)]
    pub name: SessionName,

    /// A comment to write above the step in the exported flow
    #[arg(long)]
    pub comment: Option<String>,

    /// Also print the visible tree after the step
    #[arg(long)]
    pub tree: bool,

    /// Output format
    #[arg(long, value_enum, default_value_t = TreeOutput::Toon)]
    pub output: TreeOutput,
}

#[derive(clap::Args, Debug)]
pub struct SessionProbeArgs {
    /// The selector, as one TOML inline table: `{ on_text = "OK" }`
    pub selector: String,

    #[command(flatten)]
    pub name: SessionName,

    /// Poll for up to this many milliseconds while nothing visible matches
    #[arg(long, default_value_t = 0)]
    pub timeout: u64,

    /// Output format
    #[arg(long, value_enum, default_value_t = TreeOutput::Toon)]
    pub output: TreeOutput,
}

#[derive(clap::Args, Debug)]
pub struct SessionTreeArgs {
    #[command(flatten)]
    pub name: SessionName,

    /// The full tree, off-screen elements included: a hint, never what a step judges
    #[arg(long)]
    pub full: bool,

    /// Output format
    #[arg(long, value_enum, default_value_t = TreeOutput::Toon)]
    pub output: TreeOutput,
}

#[derive(clap::Args, Debug)]
pub struct SessionScreenshotArgs {
    /// Where to write the PNG
    pub path: std::path::PathBuf,

    #[command(flatten)]
    pub name: SessionName,
}

#[derive(clap::Args, Debug)]
pub struct SessionLogsArgs {
    #[command(flatten)]
    pub name: SessionName,

    /// Seconds back from now (default: since the session opened)
    #[arg(long)]
    pub since: Option<u64>,

    /// Only lines whose tag or message contains this text, in any case
    #[arg(long)]
    pub filter: Option<String>,

    /// The most lines to show, besides crash lines
    #[arg(long)]
    pub limit: Option<usize>,

    /// The app's name in the flow, or its bundle ID (default: the session's app)
    #[arg(long)]
    pub app: Option<String>,
}

#[derive(clap::Args, Debug)]
pub struct SessionExportArgs {
    /// Where to write the .test.toml
    pub path: std::path::PathBuf,

    #[command(flatten)]
    pub name: SessionName,

    /// Replace a file the session did not open from
    #[arg(long)]
    pub overwrite: bool,
}

#[derive(clap::Args, Debug)]
pub struct SessionStopArgs {
    #[command(flatten)]
    pub name: SessionName,

    /// Skip the flow's [[teardown]] for a session started with --flow
    #[arg(long)]
    pub no_teardown: bool,
}

/// `golem tree` output formats.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeOutput {
    /// TOON: compact text, one line per element or step
    Toon,
    /// JSON
    Json,
}

#[derive(clap::Args, Debug)]
pub struct TreeArgs {
    /// Consider only devices with this OS, as a flow's `os`: ios, android,
    /// ios:26, ios:26+ or ios:latest
    #[arg(long)]
    pub os: Option<String>,

    /// Filter by device name or UDID
    #[arg(long)]
    pub device: Option<String>,

    /// Show the full tree, not only what is on screen. A hint only: not
    /// what the user sees
    #[arg(long)]
    pub full: bool,

    /// Output format
    #[arg(long, value_enum, default_value_t = TreeOutput::Toon)]
    pub output: TreeOutput,

    /// Same as `--output json`
    #[arg(long, conflicts_with = "output")]
    pub json: bool,

    /// App bundle ID to read
    #[arg(long, conflicts_with = "app")]
    pub bundle: Option<String>,

    /// App name from the golem.toml [[apps]] registry
    #[arg(long)]
    pub app: Option<String>,

    /// Show verbose metadata (CDP status, enrichment source, etc.)
    #[arg(long)]
    pub verbose: bool,
}

#[derive(clap::Args, Debug)]
pub struct CheckArgs {
    /// Flow files or directories to check (default: the flows `run` would run)
    pub files: Vec<PathBuf>,

    /// Filter by tag (repeatable; use | within a value for OR logic)
    #[arg(long = "tag")]
    pub tags: Vec<String>,

    /// Select profile-scoped app definitions, as `run --profile` does
    #[arg(long)]
    pub profile: Option<String>,

    /// Fail on warnings too
    #[arg(long)]
    pub deny_warnings: bool,

    /// Output format (repeatable): human (stderr), github (workflow
    /// annotations) and json (both on stdout)
    #[arg(long = "output", value_enum, default_value = "human")]
    pub outputs: Vec<CheckOutput>,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOutput {
    Human,
    Github,
    Json,
}

#[derive(clap::Args, Debug)]
pub struct RunArgs {
    /// Flow files or directories to run
    pub files: Vec<PathBuf>,

    /// Filter by tag (repeatable; use | within a value for OR logic)
    #[arg(long = "tag")]
    pub tags: Vec<String>,

    /// Set variable (KEY=VALUE, repeatable)
    #[arg(long = "var")]
    pub vars: Vec<String>,

    /// Deterministic seed for fake data
    #[arg(long)]
    pub seed: Option<u64>,

    /// Start at named block
    #[arg(long)]
    pub start: Option<String>,

    /// Output format for stdout (repeatable): human, json, junit, toon.
    /// Default: toon when a coding agent runs golem, else human
    #[arg(long = "output")]
    pub outputs: Vec<String>,

    /// Results directory, overwritten by each run (default: a new folder per
    /// run in .golem/results/)
    #[arg(long = "output-dir")]
    pub output_dir: Option<String>,

    /// Disable writing results to disk (no json/toon/screenshots/recordings)
    #[arg(long)]
    pub no_results: bool,

    /// Repeat the entire suite N times. `results.json` holds every run,
    /// each flow with its `run` number; a run's screenshots, recordings
    /// and traces go to `{output-dir}/run_{i}/`. A flake summary is printed at the end
    /// listing tests that didn't pass every run. Useful for chasing
    /// intermittents — `--repeat 5 --trace` gives 5 fully-traced
    /// passes. Capped at 100; the daemon schedules all N runs as
    /// independent FlowRuns, so they parallelise across available
    /// devices for free.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=100))]
    pub repeat: u32,

    /// Enable auto-recording for every block. Beats per-block opt-out
    /// only when paired without `--no-record` (which always wins).
    #[arg(long)]
    pub record: bool,

    /// Force-disable auto-recording everywhere. Beats `--record`,
    /// `[flow.options].record`, `[options].record`, and per-block opts.
    #[arg(long)]
    pub no_record: bool,

    /// Forensic capture mode for intermittent investigation. Forces
    /// recording on (beats `--no-record`) and captures a screenshot +
    /// accessibility tree at every step boundary. ~200ms/step
    /// overhead — not for regular CI runs.
    #[arg(long)]
    pub trace: bool,

    /// Skip teardown blocks
    #[arg(long)]
    pub no_teardown: bool,

    /// Show the browser window for `browse_*` steps instead of running it
    /// headless. Wins over `[flow.options].browser_headless`.
    #[arg(long)]
    pub browser_headed: bool,

    /// Keep devices running after flow
    #[arg(long)]
    pub keep_devices: bool,

    /// Max parallel devices
    #[arg(long)]
    pub max_concurrency: Option<usize>,

    /// Force target platform (ios or android). Overrides flow device constraints.
    #[arg(long)]
    pub platform: Option<String>,

    /// Run only on this device: a UDID, serial or name (exact, then a
    /// substring). With two devices of that name, add --os or use the id.
    #[arg(long)]
    pub device: Option<String>,

    /// Run only on devices with this OS, as a flow's `os`: `ios`,
    /// `android:35`, `ios:26+`, `ios:latest`.
    #[arg(long)]
    pub os: Option<String>,

    /// Run only on devices of this type: `phone` or `tablet`.
    #[arg(long = "type")]
    pub device_type: Option<String>,

    /// Select profile-scoped app definitions. Apps may declare the same
    /// `name` more than once, disambiguated by a `profile` field; this picks
    /// the matching entry per app (falling back to the profile-less default).
    #[arg(long)]
    pub profile: Option<String>,

    /// Override every flow's coverage strategy (one | min | smart | full).
    /// Handy for `--coverage one` to run a suite as a quick smoke with a
    /// single FlowRun per flow.
    #[arg(long)]
    pub coverage: Option<String>,

    /// Disable automatic performance capture
    #[arg(long)]
    pub no_perf: bool,

    /// Override every flow's accessibility audit level
    /// (off | critical | relaxed | strict). Default: relaxed.
    #[arg(long)]
    pub a11y: Option<String>,

    /// Override every flow's `a11y_min_confidence` (0.0–1.0): drop a11y
    /// findings below this confidence. 0.0 surfaces every heuristic finding;
    /// higher keeps only confident ones. Wins over `[flow.options]`.
    #[arg(long = "a11y-min-confidence")]
    pub a11y_min_confidence: Option<f32>,

    /// Verbose output: show swipe coordinates, scroll strategy, fingerprints
    #[arg(long)]
    pub verbose: bool,

    /// Debug output: show driver-level diagnostics (WebKit/CDP connection, errors)
    #[arg(long)]
    pub debug: bool,

    /// Bypass the persistent install cache for this run — every (device,
    /// bundle) pair is rebuilt + reinstalled. The cache is still updated
    /// after, so the next run benefits.
    #[arg(long)]
    pub rebuild: bool,

    /// Skip build+install entirely. If a device already has the bundle
    /// installed, golem trusts it and runs flows; if not, the flow fails
    /// loudly with an actionable message. The cache is left untouched.
    #[arg(long = "no-build")]
    pub no_build: bool,

    /// Iterate against a JS dev server (Expo/Metro) instead of rebuilding
    /// per change. Skips the build: a dev build already on the device is
    /// trusted, and one that is missing is installed by the app's install
    /// script, which the install cache does not record. golem waits for the
    /// dev server before running and fails with H503 if it never answers;
    /// the per-flow relaunch then re-fetches the current bundle, so a JS edit
    /// needs no reinstall. With an `[[apps]]` `dev_server`, golem starts the
    /// server when none answers, and stops it after the last `--dev` run.
    #[arg(long)]
    pub dev: bool,

    /// Port the `--dev` dev server listens on. Metro's default is 8081.
    #[arg(long = "dev-port", default_value_t = 8081)]
    pub dev_port: u16,

    /// How long `--dev` waits for the dev server to answer before failing
    /// with H503. Format: `30s`, `2m`. Default: 30s — raise it when the
    /// bundler's own startup (config load, file crawl) is slower than that.
    #[arg(long = "dev-wait")]
    pub dev_wait: Option<String>,

    /// Hard cap on how long a FlowRun blocks in the device queue before
    /// failing with "no device available". Format: `30m`, `1h`, `90s`,
    /// `1h30m`. Default: unbounded — the per-flow `max_runtime` breaker
    /// guarantees forward progress by freeing wedged devices. Set for
    /// CI usage with a wall-clock budget. `[options].max_device_wait` in
    /// golem.toml sets the same cap project-wide; this flag wins over it.
    #[arg(long = "max-device-wait")]
    pub max_device_wait: Option<String>,

    /// Hidden: drive the suite against the device-free StubDriver using the
    /// TOML stub script at this path (in-process integration tests only).
    /// The stub driver is compiled out of release builds, so this flag is a
    /// no-op there. See `golem-cli/tests/`.
    #[arg(long, hide = true)]
    pub stub: Option<PathBuf>,
}

#[derive(clap::Args, Debug)]
pub struct CreateArgs {
    /// Name of the flow to create
    pub name: String,
}

/// Parse CLI `--var` arguments into key-value pairs.
///
/// Each element must be in `KEY=VALUE` format.
pub fn parse_var_args(vars: &[String]) -> Result<Vec<(String, String)>, anyhow::Error> {
    vars.iter()
        .map(|v| {
            let (key, value) = v.split_once('=').ok_or_else(|| {
                anyhow::anyhow!("Invalid --var format: '{}'. Expected KEY=VALUE", v)
            })?;
            Ok((key.to_string(), value.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// Helper: parse a command line, prepending the binary name.
    fn parse(args: &[&str]) -> Cli {
        let mut full = vec!["golem"];
        full.extend_from_slice(args);
        Cli::parse_from(full)
    }

    // 1. `run` with no extra args
    #[test]
    fn run_no_args() {
        let cli = parse(&["run"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(run.files.is_empty());
        assert!(run.tags.is_empty());
        assert!(!run.record);
    }

    // 2. `run file.test.toml`
    #[test]
    fn run_single_file() {
        let cli = parse(&["run", "file.test.toml"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.files, vec![PathBuf::from("file.test.toml")]);
    }

    // 3. `run --tag smoke --tag critical`
    #[test]
    fn run_multiple_tags() {
        let cli = parse(&["run", "--tag", "smoke", "--tag", "critical"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.tags, vec!["smoke", "critical"]);
    }

    // 4. `run --var email=test@example.com`
    #[test]
    fn run_var() {
        let cli = parse(&["run", "--var", "email=test@example.com"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.vars, vec!["email=test@example.com"]);
    }

    // 5. `run --seed 12345`
    #[test]
    fn run_seed() {
        let cli = parse(&["run", "--seed", "12345"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.seed, Some(12345));
    }

    // 6. `run --start block_name`
    #[test]
    fn run_start() {
        let cli = parse(&["run", "--start", "block_name"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.start.as_deref(), Some("block_name"));
    }

    // 7. `run --output json`
    #[test]
    fn run_output() {
        let cli = parse(&["run", "--output", "json"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.outputs, vec!["json"]);
    }

    // 8. `run --no-teardown --keep-devices`
    #[test]
    fn run_bool_flags() {
        let cli = parse(&["run", "--no-teardown", "--keep-devices"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(run.no_teardown);
        assert!(run.keep_devices);
        assert!(!run.record);
    }

    // 9. `devices` subcommand
    #[test]
    fn devices_subcommand() {
        let cli = parse(&["devices"]);
        assert!(matches!(cli.command, Commands::Devices));
    }

    // 10. `init` subcommand
    #[test]
    fn init_subcommand() {
        let cli = parse(&["init"]);
        assert!(matches!(cli.command, Commands::Init));
    }

    // 11. `create my_flow`
    #[test]
    fn create_subcommand() {
        let cli = parse(&["create", "my_flow"]);
        let Commands::Create(create) = cli.command else {
            panic!("expected Create");
        };
        assert_eq!(create.name, "my_flow");
    }

    // 12. parse_var_args valid input
    #[test]
    fn parse_var_args_valid() {
        let vars = vec![
            "email=test@example.com".to_string(),
            "name=John Doe".to_string(),
        ];
        let result = parse_var_args(&vars).expect("should parse");
        assert_eq!(
            result,
            vec![
                ("email".to_string(), "test@example.com".to_string()),
                ("name".to_string(), "John Doe".to_string()),
            ]
        );
    }

    // 13. parse_var_args invalid input (no =)
    #[test]
    fn parse_var_args_invalid() {
        let vars = vec!["no_equals_sign".to_string()];
        let result = parse_var_args(&vars);
        assert!(result.is_err());
        let err_msg = format!("{}", result.expect_err("should be an error"));
        assert!(err_msg.contains("no_equals_sign"));
    }

    // 14. Multiple --output flags
    #[test]
    fn run_multiple_outputs() {
        let cli = parse(&[
            "run", "--output", "human", "--output", "json", "--output", "junit",
        ]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.outputs, vec!["human", "json", "junit"]);
    }

    // 15. `run --no-perf`
    #[test]
    fn run_no_perf() {
        let cli = parse(&["run", "--no-perf"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(run.no_perf);
    }

    // 15b. no-perf defaults to false
    #[test]
    fn run_no_perf_default() {
        let cli = parse(&["run"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(!run.no_perf);
    }

    // 16. Multiple files
    #[test]
    fn run_multiple_files() {
        let cli = parse(&["run", "login.test.toml", "signup.test.toml", "flows/"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(
            run.files,
            vec![
                PathBuf::from("login.test.toml"),
                PathBuf::from("signup.test.toml"),
                PathBuf::from("flows/"),
            ]
        );
    }

    // 17. `--output` omitted parses as no formats, which `agent::run_outputs`
    // resolves, so an explicit `--output human` stays distinguishable.
    #[test]
    fn run_output_omitted_is_empty() {
        let cli = parse(&["run"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(
            run.outputs.is_empty(),
            "outputs SHALL be empty when --output omitted"
        );
    }

    // 18. `--repeat` defaults to 1
    #[test]
    fn run_repeat_default_is_one() {
        let cli = parse(&["run"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.repeat, 1, "repeat SHALL default to 1");
    }

    // 19. `--repeat` accepts the documented boundaries 1 and 100
    #[test]
    fn run_repeat_boundaries_accepted() {
        let lo = parse(&["run", "--repeat", "1"]);
        let Commands::Run(run_lo) = lo.command else {
            panic!("expected Run");
        };
        assert_eq!(run_lo.repeat, 1, "repeat=1 SHALL be accepted");

        let hi = parse(&["run", "--repeat", "100"]);
        let Commands::Run(run_hi) = hi.command else {
            panic!("expected Run");
        };
        assert_eq!(run_hi.repeat, 100, "repeat=100 SHALL be accepted");
    }

    // `--version` and `-V` SHALL print golem's version, as agents check first.
    #[test]
    fn version_flag_prints_the_version() {
        for flag in ["--version", "-V"] {
            let err = Cli::try_parse_from(["golem", flag]).expect_err("clap exits");
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
            assert!(err.to_string().contains(env!("CARGO_PKG_VERSION")), "{err}");
        }
    }

    // 20. `--repeat 0` is below the range and SHALL be rejected
    #[test]
    fn run_repeat_zero_rejected() {
        let res = Cli::try_parse_from(["golem", "run", "--repeat", "0"]);
        assert!(
            res.is_err(),
            "repeat=0 SHALL be rejected (range starts at 1)"
        );
    }

    // 21. `--repeat 101` is above the range and SHALL be rejected
    #[test]
    fn run_repeat_above_cap_rejected() {
        let res = Cli::try_parse_from(["golem", "run", "--repeat", "101"]);
        assert!(
            res.is_err(),
            "repeat=101 SHALL be rejected (range capped at 100)"
        );
    }

    // 22. recording flags all default to false
    #[test]
    fn run_recording_flags_default_false() {
        let cli = parse(&["run"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(!run.record, "record SHALL default false");
        assert!(!run.no_record, "no_record SHALL default false");
        assert!(!run.trace, "trace SHALL default false");
    }

    // 23. `--record --no-record --trace` all set independently (no parse-time conflict)
    #[test]
    fn run_recording_flags_coexist() {
        let cli = parse(&["run", "--record", "--no-record", "--trace"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(run.record, "record SHALL be set");
        assert!(run.no_record, "no_record SHALL be set");
        assert!(run.trace, "trace SHALL be set");
    }

    // 24. `--output-dir` and `--no-results`
    #[test]
    fn run_output_dir_and_no_results() {
        let cli = parse(&["run", "--output-dir", "out/dir", "--no-results"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.output_dir.as_deref(), Some("out/dir"));
        assert!(run.no_results, "no_results SHALL be set");
    }

    // 25. cache/build flags: --rebuild, --no-build, --max-concurrency, --max-wait
    #[test]
    fn run_build_and_queue_flags() {
        let cli = parse(&[
            "run",
            "--rebuild",
            "--no-build",
            "--max-concurrency",
            "4",
            "--max-device-wait",
            "1h30m",
        ]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(run.rebuild, "rebuild SHALL be set");
        assert!(run.no_build, "no_build SHALL be set");
        assert_eq!(run.max_concurrency, Some(4));
        assert_eq!(run.max_device_wait.as_deref(), Some("1h30m"));
    }

    // 26. `--dev` and its port. The port defaults to Metro's 8081 so the
    //     common case is a bare `--dev`.
    #[test]
    fn run_dev_mode_flags() {
        let bare = parse(&["run", "--dev"]);
        let Commands::Run(run) = bare.command else {
            panic!("expected Run");
        };
        assert!(run.dev, "dev SHALL be set");
        assert_eq!(run.dev_port, 8081, "dev_port SHALL default to 8081");
        assert!(
            !run.no_build,
            "--dev SHALL NOT set no_build on the parsed args — \
             the implication is resolved when the config is built"
        );

        assert!(run.dev_wait.is_none(), "dev_wait SHALL default to unset");

        let ported = parse(&["run", "--dev", "--dev-port", "19000", "--dev-wait", "2m"]);
        let Commands::Run(run) = ported.command else {
            panic!("expected Run");
        };
        assert_eq!(run.dev_port, 19000, "--dev-port SHALL override the default");
        assert_eq!(run.dev_wait.as_deref(), Some("2m"));
    }

    // 27. A run with no --dev leaves dev mode off.
    #[test]
    fn run_without_dev_is_not_dev_mode() {
        let cli = parse(&["run"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(!run.dev, "dev SHALL default off");
    }

    // 26. --platform and --coverage overrides
    #[test]
    fn run_platform_and_coverage() {
        let cli = parse(&["run", "--platform", "ios", "--coverage", "one"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert_eq!(run.platform.as_deref(), Some("ios"));
        assert_eq!(run.coverage.as_deref(), Some("one"));
    }

    // 27. seed/start/output-dir/platform default to None
    #[test]
    fn run_optionals_default_none() {
        let cli = parse(&["run"]);
        let Commands::Run(run) = cli.command else {
            panic!("expected Run");
        };
        assert!(run.seed.is_none(), "seed SHALL default None");
        assert!(run.start.is_none(), "start SHALL default None");
        assert!(run.output_dir.is_none(), "output_dir SHALL default None");
        assert!(run.platform.is_none(), "platform SHALL default None");
        assert!(run.coverage.is_none(), "coverage SHALL default None");
        assert!(
            run.max_concurrency.is_none(),
            "max_concurrency SHALL default None"
        );
        assert!(
            run.max_device_wait.is_none(),
            "max_device_wait SHALL default None"
        );
    }

    // 28. `tree` with no args: all options None/false
    #[test]
    fn tree_defaults() {
        let cli = parse(&["tree"]);
        let Commands::Tree(tree) = cli.command else {
            panic!("expected Tree");
        };
        assert!(tree.os.is_none());
        assert!(tree.device.is_none());
        assert!(!tree.full);
        assert!(!tree.json);
        assert!(tree.bundle.is_none());
        assert!(!tree.verbose);
    }

    // 29. `tree` with all options populated
    #[test]
    fn tree_all_options() {
        let cli = parse(&[
            "tree",
            "--os",
            "android:36",
            "--device",
            "emulator-5554",
            "--full",
            "--json",
            "--bundle",
            "com.example.app",
            "--verbose",
        ]);
        let Commands::Tree(tree) = cli.command else {
            panic!("expected Tree");
        };
        assert_eq!(tree.os.as_deref(), Some("android:36"));
        assert_eq!(tree.device.as_deref(), Some("emulator-5554"));
        assert!(tree.full, "full SHALL be set");
        assert!(tree.json, "json SHALL be set");
        assert_eq!(tree.bundle.as_deref(), Some("com.example.app"));
        assert!(tree.verbose, "verbose SHALL be set");
    }

    // 30. `installscript` subcommand parses
    #[test]
    fn install_script_subcommand() {
        let cli = parse(&["install-script"]);
        assert!(matches!(cli.command, Commands::InstallScript(_)));
    }

    #[test]
    fn install_script_print_and_template_flags() {
        let Commands::InstallScript(a) = parse(&["install-script", "--print", "expo"]).command
        else {
            panic!("expected InstallScript");
        };
        assert_eq!(a.print, Some(crate::scaffold::InstallFramework::Expo));
        let Commands::InstallScript(a) = parse(&[
            "install-script",
            "--template",
            "nativescript",
            "--app",
            "mobile",
            "--path",
            "apps/r",
        ])
        .command
        else {
            panic!("expected InstallScript");
        };
        assert_eq!(
            a.template,
            Some(crate::scaffold::InstallFramework::NativeScript)
        );
        assert!(Cli::try_parse_from(["golem", "install-script", "--app", "x"]).is_err());
        let about = <Cli as clap::CommandFactory>::command()
            .find_subcommand("install-script")
            .and_then(|c| c.get_about())
            .map(|a| a.to_string())
            .unwrap_or_default();
        assert!(about.contains("--print <framework>"), "{about}");
    }

    // 31. `cache info` nested subcommand
    #[test]
    fn cache_info_subcommand() {
        let cli = parse(&["cache", "info"]);
        let Commands::Cache(cache) = cli.command else {
            panic!("expected Cache");
        };
        assert!(matches!(cache.command, CacheCommands::Info));
    }

    // 31b. `cache clear` nested subcommand
    #[test]
    fn cache_clear_subcommand() {
        let cli = parse(&["cache", "clear"]);
        let Commands::Cache(cache) = cli.command else {
            panic!("expected Cache");
        };
        assert!(matches!(cache.command, CacheCommands::Clear));
    }

    // 32. `cache` without a subcommand SHALL fail (subcommand is required)
    #[test]
    fn cache_requires_subcommand() {
        let res = Cli::try_parse_from(["golem", "cache"]);
        assert!(res.is_err(), "cache without subcommand SHALL be rejected");
    }

    // 33. `create` without a name SHALL fail (positional is required)
    #[test]
    fn create_requires_name() {
        let res = Cli::try_parse_from(["golem", "create"]);
        assert!(res.is_err(), "create without name SHALL be rejected");
    }

    // 34. an unknown subcommand SHALL fail
    #[test]
    fn unknown_subcommand_rejected() {
        let res = Cli::try_parse_from(["golem", "frobnicate"]);
        assert!(res.is_err(), "unknown subcommand SHALL be rejected");
    }

    // 35. parse_var_args: empty input yields empty vec
    #[test]
    fn parse_var_args_empty() {
        let result = parse_var_args(&[]).expect("empty input should parse");
        assert!(result.is_empty(), "empty input SHALL yield empty vec");
    }

    // 36. parse_var_args: value containing '=' splits only on the first '='
    #[test]
    fn parse_var_args_value_with_equals() {
        let vars = vec!["token=a=b=c".to_string()];
        let result = parse_var_args(&vars).expect("should parse");
        assert_eq!(
            result,
            vec![("token".to_string(), "a=b=c".to_string())],
            "split SHALL occur only on the first '='"
        );
    }

    // 37. parse_var_args: empty value (KEY=) is allowed and yields empty string
    #[test]
    fn parse_var_args_empty_value() {
        let vars = vec!["key=".to_string()];
        let result = parse_var_args(&vars).expect("should parse");
        assert_eq!(result, vec![("key".to_string(), String::new())]);
    }

    // 38. parse_var_args: empty key (=value) is allowed and yields empty key
    #[test]
    fn parse_var_args_empty_key() {
        let vars = vec!["=value".to_string()];
        let result = parse_var_args(&vars).expect("should parse");
        assert_eq!(result, vec![(String::new(), "value".to_string())]);
    }

    // 39. parse_var_args: one invalid among valid entries fails the whole parse
    #[test]
    fn parse_var_args_fails_fast_on_any_invalid() {
        let vars = vec![
            "good=1".to_string(),
            "bad".to_string(),
            "alsogood=2".to_string(),
        ];
        let result = parse_var_args(&vars);
        assert!(result.is_err(), "any invalid entry SHALL fail the parse");
        let msg = format!("{}", result.expect_err("should be error"));
        assert!(msg.contains("bad"), "error SHALL name the offending value");
        assert!(
            msg.contains("KEY=VALUE"),
            "error SHALL mention the expected KEY=VALUE format"
        );
    }

    // 40. `doctor` parses to the Doctor variant; flags default false (= runtime).
    #[test]
    fn doctor_no_args() {
        let Commands::Doctor(args) = parse(&["doctor"]).command else {
            panic!("expected Doctor");
        };
        assert!(!args.build && !args.runtime, "no flags = default runtime");
    }

    // 41. `doctor --build --runtime` sets both flags (check everything).
    #[test]
    fn doctor_build_and_runtime() {
        let Commands::Doctor(args) = parse(&["doctor", "--build", "--runtime"]).command else {
            panic!("expected Doctor");
        };
        assert!(args.build && args.runtime);
    }
}
