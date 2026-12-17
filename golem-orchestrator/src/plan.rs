//! Plan phase: parse flows, merge project defaults, expand device coverage,
//! emit `FlowRun`s with `DeviceSlot` requirements.
//!
//! **Invariant**: a `DeviceSlot` describes WHAT a device must satisfy —
//! UDIDs are never pinned at plan time. The runtime scheduler picks any
//! free matching device per slot. This lets a suite with 20 FlowRuns all
//! needing `ios:26` run on any 5 available sims (queue grabs whichever
//! frees up first).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
#[cfg(test)]
use golem_devices::DeviceState;
use golem_devices::{DeviceInfo, DeviceType, OsVersionSpec, Platform};
use golem_parser::mixin::expand_mixins;
use golem_parser::{parse_flow, AppConfig, CoverageStrategy, FlowFile, ProjectAppConfig};

use crate::install_matrix::{build_install_matrix, InstallEntry};

/// A parsed flow after project-level `[[apps]]` merge and mixin expansion.
#[derive(Debug, Clone)]
pub struct ParsedFlow {
    pub path: PathBuf,
    pub flow: FlowFile,
}

/// One execution of the flow. `slots.len() == 1` for single-device flows;
/// `> 1` for coordinated multi-device flows (chat-test pattern — deferred to
/// roadmap, the struct supports it).
///
/// `coverage_group` + `covers_boxes` wire this run into an execute-time
/// adaptive coverage pool. When set, the scheduler consults the group's
/// progress tracker before launching: once the group has met its stop
/// condition (max_runs reached or all boxes ticked), remaining members skip.
/// `covers_boxes` holds indices into the group's flat tick-box pool that
/// this run's slots are guaranteed to tick on success; the tracker unions
/// them in (plus any bonus boxes the picked device coincidentally satisfies).
#[derive(Debug, Clone)]
pub struct FlowRun {
    pub flow_idx: usize,
    pub slots: Vec<DeviceSlot>,
    pub coverage_group: Option<usize>,
    pub covers_boxes: Vec<usize>,
    /// Repeat-index for `--repeat N` invocations. 0..N-1. Always 0
    /// when N=1. Drives the per-FlowRun output dir override
    /// (`{output_dir}/run_{repeat_index+1}/`) and flows through into
    /// `FlowStarted` / `FlowFinished` events so renderers and the
    /// flake-summary tally can group by run.
    pub repeat_index: u32,
}

/// Coverage group: shared goal across a set of FlowRuns. Used by `One`
/// (stop after `max_runs` successful runs — typically 1) and `Smart`
/// (stop once every box in the pool has been ticked by at least one
/// picked device). `Min` and `Full` do not use groups; their `FlowRun`s
/// carry `coverage_group: None`.
///
/// `max_runs` is `Option<u32>` to leave room for JIT-N variants
/// (e.g. `coverage = "two"`) without another schema change; `None` means
/// "no run-count cap, stop on full tick-box coverage".
#[derive(Debug, Clone)]
pub struct CoverageGroup {
    pub flow_idx: usize,
    pub strategy: CoverageStrategy,
    /// Flat tick-box pool. Indices into this Vec are used by
    /// `FlowRun.covers_boxes` and by the progress tracker.
    pub boxes: Vec<DeviceSlot>,
    pub max_runs: Option<u32>,
}

/// Device-matching requirements, a.k.a. a "tick box". `None` means "any"
/// on that dimension — a device satisfies the slot when every `Some(_)`
/// field matches the device's actual attributes. Each slot represents
/// one coverage point: the flow is considered to cover this slot once a
/// matching device runs it.
///
/// `platform: None` means the flow is platform-agnostic (responsive-design
/// style) — any platform's device can tick the box so long as the apps are
/// installable there. The scheduler performs the install-matrix
/// intersection when picking.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceSlot {
    pub platform: Option<Platform>,
    pub os_version: Option<OsVersionSpec>,
    pub device_type: Option<DeviceType>,
    pub physical: Option<bool>,
    pub name: Option<String>,
    pub playstore: Option<bool>,
    pub accessibility_label: Option<String>,
    /// Optional boot-state requirement. Only set for the default
    /// empty-devices-block case, where the plan emits one partial box per
    /// currently-booted platform so the suite runs on whatever's up.
    pub booted: Option<bool>,
    /// Apps to install on this slot's device. Multi-app flows may pack 2+
    /// when their constraints permit (default sharing).
    pub apps: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ParsedSuite {
    pub flows: Vec<ParsedFlow>,
    pub flow_runs: Vec<FlowRun>,
    /// Coverage groups referenced by `FlowRun.coverage_group` indices.
    /// Empty for suites whose flows all use Min or Full.
    pub coverage_groups: Vec<CoverageGroup>,
    pub install_matrix: Vec<InstallEntry>,
    /// Pre-formatted availability summary — one line per unique slot shape
    /// (e.g. `ios/v26/phone`) with counts of matching devices from the
    /// plan-time snapshot (total, booted, shutdown). Diagnostic; surfaces
    /// via the `SuitePlanned` event for `--verbose` display.
    pub device_availability: Vec<String>,
    /// Flows whose file could not be read, parsed, or mixin-expanded.
    /// Kept out of `flows` / `flow_runs` so a single bad file doesn't abort
    /// the suite — the scheduler converts each entry into a failed
    /// FlowReport.
    pub parse_failures: Vec<ParseFailure>,
    /// Pre-formatted lint warnings collected during parse. Empty when
    /// every flow is lint-clean. Surfaced via the `SuiteLint` event.
    pub lint_warnings: Vec<String>,
}

/// A flow file that failed to load before the Plan could expand it.
#[derive(Debug, Clone)]
pub struct ParseFailure {
    pub path: PathBuf,
    pub error: String,
}

/// Parse flows, merge project apps, discover a device snapshot (for
/// `:latest:N` expansion + feasibility), and emit the full suite plan.
///
/// `coverage_override` forces every flow's coverage strategy when set —
/// mirrors the CLI `--coverage` flag. Flow-level `[flow.options].coverage`
/// is ignored while the override is in effect.
///
/// `stub` skips host device discovery and plans against an empty snapshot.
/// Not "no devices found" — a deliberately device-free plan: the empty
/// snapshot takes the abstract-fallback branch in `expand_*`, so a stub
/// suite plans identically on any host (with or without sims/emulators
/// installed) rather than tripping the coverage feasibility check against
/// whatever the host happens to have booted. The `StubDriver` supplies the
/// synthetic device downstream at slot-build time.
#[allow(clippy::too_many_arguments)]
pub async fn plan(
    flow_paths: &[PathBuf],
    project_apps: &[ProjectAppConfig],
    project_root: &Path,
    platform_override: Option<Platform>,
    coverage_override: Option<CoverageStrategy>,
    repeat: u32,
    active_profile: Option<&str>,
    stub: bool,
) -> Result<ParsedSuite> {
    let mut flows: Vec<ParsedFlow> = Vec::with_capacity(flow_paths.len());
    let mut parse_failures: Vec<ParseFailure> = Vec::new();
    let mut lint_warnings: Vec<String> = Vec::new();
    // `golem.toml`'s `[vars]` / `[options]` / `[[teardown]]` are read here
    // rather than threaded in from the CLI: plan is the one place every flow
    // is parsed, so both the direct and the orchestrator-daemon paths inherit
    // the merge. A malformed golem.toml is not fatal — the CLI has already
    // parsed the same file for `[[apps]]` and reported it.
    let project_defaults = golem_parser::config::load_project_config(project_root)
        .ok()
        .flatten();
    for path in flow_paths {
        match parse_one(
            path,
            project_apps,
            project_defaults.as_ref(),
            project_root,
            active_profile,
        ) {
            Ok((flow, profile_notes)) => {
                // Structural checks, on the merged and mixin-expanded flow so
                // a `goto` into a mixin's block or devices inherited from
                // golem.toml read correctly. These are errors, not lints: a
                // dangling `goto` or an action nothing implements cannot
                // produce a meaningful run, and finding out after an emulator
                // boot and an install wastes minutes per flow.
                //
                // Reported as a ParseFailure rather than aborting: one bad
                // flow file fails on its own and the rest of the suite still
                // runs, which is how an unparseable file already behaves.
                let mut errors = flow_errors(&flow, path);
                let subflows = subflow_problems(&flow, path);
                errors.extend(subflows.errors.iter().map(ToString::to_string));
                if !errors.is_empty() {
                    let detail = errors.join("; ");
                    parse_failures.push(ParseFailure {
                        path: path.clone(),
                        error: format!(
                            "{} validation error{}: {detail}",
                            errors.len(),
                            if errors.len() == 1 { "" } else { "s" },
                        ),
                    });
                    continue;
                }
                lint_warnings.extend(profile_notes);
                lint_warnings.extend(lint_warnings_for(path, &flow));
                lint_warnings.extend(subflows.warnings.into_iter().map(|(_, w)| w));
                flows.push(ParsedFlow {
                    path: path.clone(),
                    flow,
                });
            }
            Err(e) => parse_failures.push(ParseFailure {
                path: path.clone(),
                error: format!("{e:#}"),
            }),
        }
    }

    // Before any device work: a suite that drives a browser needs one on the
    // host, and finding that out after a 70-second emulator boot wastes the
    // run. Suites with no `browse_*` step never probe.
    golem_browser::preflight(flows.iter().map(|pf| &pf.flow))?;

    let snapshot = if stub {
        Vec::new()
    } else {
        device_snapshot().await
    };

    let mut flow_runs: Vec<FlowRun> = Vec::new();
    let mut coverage_groups: Vec<CoverageGroup> = Vec::new();
    for (idx, pf) in flows.iter().enumerate() {
        flow_runs.extend(expand_flow(
            idx,
            &pf.flow,
            &snapshot,
            platform_override,
            coverage_override,
            &mut coverage_groups,
        )?);
    }

    // --repeat: replicate the entire (flow_runs + coverage_groups)
    // batch N times. Each replica is tagged with its `repeat_index`
    // and gets its own coverage groups (cloned with adjusted indices)
    // so smart/one strategies operate per-run for valid flake
    // comparison.
    let repeat = repeat.max(1);
    if repeat > 1 {
        let base_groups = coverage_groups.clone();
        let base_runs = flow_runs.clone();
        coverage_groups.clear();
        flow_runs.clear();
        for run_idx in 0..repeat {
            let group_base = coverage_groups.len();
            coverage_groups.extend(base_groups.iter().cloned());
            for run in &base_runs {
                let mut r = run.clone();
                r.repeat_index = run_idx;
                if let Some(g) = r.coverage_group {
                    r.coverage_group = Some(group_base + g);
                }
                flow_runs.push(r);
            }
        }
    }

    let install_matrix = build_install_matrix(&flows, &flow_runs, project_root);
    let device_availability = compute_device_availability(&flow_runs, &snapshot);

    Ok(ParsedSuite {
        flows,
        flow_runs,
        coverage_groups,
        install_matrix,
        device_availability,
        parse_failures,
        lint_warnings,
    })
}

/// Read + parse + merge + mixin-expand one flow file. Returns an error for
/// any of the three steps so `plan()` can bucket the failure.
pub(crate) fn parse_one(
    path: &Path,
    project_apps: &[ProjectAppConfig],
    project_defaults: Option<&golem_parser::config::ProjectConfig>,
    project_root: &Path,
    active_profile: Option<&str>,
) -> Result<(FlowFile, Vec<String>)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading flow file {}", path.display()))?;
    prepare_flow(
        &text,
        path,
        project_apps,
        project_defaults,
        project_root,
        active_profile,
    )
}

/// Parse + merge + mixin-expand a flow's text, as if it were the file at
/// `path`: mixins resolve from that file's directory.
fn prepare_flow(
    text: &str,
    path: &Path,
    project_apps: &[ProjectAppConfig],
    project_defaults: Option<&golem_parser::config::ProjectConfig>,
    project_root: &Path,
    active_profile: Option<&str>,
) -> Result<(FlowFile, Vec<String>)> {
    let mut flow =
        parse_flow(text).with_context(|| format!("parsing flow file {}", path.display()))?;
    // Project defaults lose to anything the flow states itself, so the merge
    // happens before profile resolution and mixin expansion — both of which
    // read the flow's own values.
    if let Some(defaults) = project_defaults {
        flow = golem_parser::config::merge_config(defaults, &flow);
    }
    let profile_notes = resolve_app_profiles(&mut flow, project_apps, active_profile)
        .with_context(|| format!("resolving app profiles in {}", path.display()))?;

    let flow_dir = path.parent().unwrap_or(Path::new("."));
    for block in &mut flow.block {
        block.steps = expand_mixins(&block.steps, flow_dir, project_root)
            .with_context(|| format!("expanding mixins in {}", path.display()))?;
    }
    for teardown in &mut flow.teardown {
        teardown.steps = expand_mixins(&teardown.steps, flow_dir, project_root)
            .with_context(|| format!("expanding mixins in the teardown of {}", path.display()))?;
    }

    Ok((flow, profile_notes))
}

/// A problem found before any device work, in the file it is in: the flow,
/// or a mixin or `run_flow` subflow it uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowProblem {
    pub file: PathBuf,
    /// 1-based, for a TOML syntax error.
    pub line: Option<usize>,
    /// 1-based, for a TOML syntax error.
    pub column: Option<usize>,
    pub message: String,
}

impl FlowProblem {
    pub fn new(file: &Path, message: impl Into<String>) -> Self {
        Self {
            file: file.to_path_buf(),
            line: None,
            column: None,
            message: message.into(),
        }
    }

    /// From an error loading `path`. Points at the innermost file the error
    /// names (a mixin, say), and at the line and column of a TOML syntax
    /// error.
    pub fn from_load_error(path: &Path, e: &anyhow::Error) -> Self {
        let (file, e) = match e.downcast_ref::<golem_parser::InFile>() {
            Some(f) => (f.path.clone(), f.error()),
            None => (path.to_path_buf(), e),
        };
        let Some(syntax) = e.chain().find_map(|c| c.downcast_ref::<toml::de::Error>()) else {
            return Self::new(&file, format!("{e:#}"));
        };
        let position = syntax.span().and_then(|span| {
            let text = std::fs::read_to_string(&file).ok()?;
            Some(line_column(&text, span.start))
        });
        Self {
            line: position.map(|p| p.0),
            column: position.map(|p| p.1),
            message: syntax.message().to_string(),
            file,
        }
    }
}

impl std::fmt::Display for FlowProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.line, self.column) {
            (Some(line), Some(column)) => write!(
                f,
                "{}:{line}:{column}: {}",
                self.file.display(),
                self.message
            ),
            _ => write!(f, "{}: {}", self.file.display(), self.message),
        }
    }
}

/// 1-based line and column (in characters) of byte `offset` in `text`.
fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    (line, before[line_start..].chars().count() + 1)
}

/// What the `run_flow` subflows of a flow hold, checked before any device
/// work.
#[derive(Debug, Default)]
pub(crate) struct SubflowCheck {
    pub errors: Vec<FlowProblem>,
    /// Each lint with the subflow it is in.
    pub warnings: Vec<(PathBuf, String)>,
}

/// Parse and validate each `run_flow` subflow of `flow` (at `path`), and
/// theirs, as the executor loads them: the file alone, with no golem.toml
/// merge or mixin expansion. Otherwise a broken subflow surfaces only when
/// the run reaches its block. A missing file is `flow_errors`' to report,
/// and a path with `${…}` is known only at run time, so both are skipped.
/// Each subflow is checked once, which also ends a cycle.
pub(crate) fn subflow_problems(flow: &FlowFile, path: &Path) -> SubflowCheck {
    let mut out = SubflowCheck::default();
    let mut seen = std::collections::HashSet::new();
    seen.insert(path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
    check_subflows(flow, path, &mut seen, &mut out);
    out
}

fn check_subflows(
    flow: &FlowFile,
    path: &Path,
    seen: &mut std::collections::HashSet<PathBuf>,
    out: &mut SubflowCheck,
) {
    let dir = path.parent().unwrap_or(Path::new("."));
    for child in flow.block.iter().filter_map(|b| b.run_flow.as_deref()) {
        let child_path = dir.join(child);
        if child.contains("${") || !child_path.is_file() {
            continue;
        }
        let key = child_path
            .canonicalize()
            .unwrap_or_else(|_| child_path.clone());
        if !seen.insert(key) {
            continue;
        }
        let parsed = std::fs::read_to_string(&child_path)
            .with_context(|| format!("reading sub-flow {}", child_path.display()))
            .and_then(|text| parse_flow(&text));
        let child_flow = match parsed {
            Ok(f) => f,
            Err(e) => {
                out.errors
                    .push(FlowProblem::from_load_error(&child_path, &e));
                continue;
            }
        };
        out.errors.extend(
            golem_parser::validation::validate_flow(&child_flow)
                .into_iter()
                .map(|e| FlowProblem::new(&child_path, e.message)),
        );
        out.warnings.extend(
            lint_warnings_for(&child_path, &child_flow)
                .into_iter()
                .map(|w| (child_path.clone(), w)),
        );
        check_subflows(&child_flow, &child_path, seen, out);
    }
}

/// What stops the flow at `path` from running: `validate_flow`'s errors,
/// and each `run_flow` file that does not exist, which the executor would
/// find only when it reaches the block.
pub(crate) fn flow_errors(flow: &FlowFile, path: &Path) -> Vec<String> {
    let dir = path.parent().unwrap_or(Path::new("."));
    golem_parser::validation::validate_flow(flow)
        .into_iter()
        .map(|e| e.message)
        .chain(flow.block.iter().filter_map(|b| {
            let child = b.run_flow.as_deref()?;
            (!dir.join(child).is_file()).then(|| {
                format!(
                    "Block '{}': run_flow file '{child}' does not exist",
                    b.name.as_deref().unwrap_or("<unnamed>")
                )
            })
        }))
        .collect()
}

/// Check a flow that is not yet a file as `golem run` checks it before any
/// device work: golem.toml merged, mixins expanded, `validate_flow`.
/// Returns the warnings the run would print.
pub fn check_flow_text(text: &str, path: &Path, project_root: &Path) -> Result<Vec<String>> {
    let (project, _) = crate::project::ProjectConfig::load_from(project_root)?;
    let defaults = golem_parser::config::load_project_config(project_root)
        .ok()
        .flatten();
    let (flow, notes) = prepare_flow(
        text,
        path,
        &project.apps,
        defaults.as_ref(),
        project_root,
        None,
    )?;
    let errors = flow_errors(&flow, path);
    if !errors.is_empty() {
        anyhow::bail!("the flow does not validate: {}", errors.join("; "));
    }
    Ok(notes
        .into_iter()
        .chain(lint_warnings_for(path, &flow))
        .collect())
}

/// Soft lints — warnings but not failures, except under `golem check
/// --deny-warnings`. A run surfaces them through the `SuiteLint` event so
/// remote clients see them too.
pub(crate) fn lint_warnings_for(path: &Path, flow: &FlowFile) -> Vec<String> {
    let mut warnings: Vec<String> = golem_parser::validation::lint_within_no_op(flow)
        .into_iter()
        .map(|issue| {
            let block = issue.block_name.as_deref().unwrap_or("<unnamed>");
            format!(
                "{}:{}::{} `within` is set on action `{}` which doesn't \
                 consume it — only `scroll` and steps with `auto_scroll = true` \
                 use `within`. See docs/actions-reference.md §swipe.",
                path.display(),
                block,
                issue.step_index,
                issue.action,
            )
        })
        .collect();
    warnings.extend(
        golem_parser::validation::lint_unknown_step_fields(flow)
            .into_iter()
            .map(|issue| {
                let block = issue.block_name.as_deref().unwrap_or("<unnamed>");
                let hint = match issue.suggestion {
                    Some(field) => format!("did you mean `{field}`?"),
                    None => "`on_` is golem's selector prefix — check the spelling".to_string(),
                };
                format!(
                    "{}:{}::{} `{}` on action `{}` is not a step field, so it \
                     was ignored — {} A step whose selector keys are all \
                     misspelled has no criteria at all and matches the first \
                     element on screen, so the step passes against the wrong \
                     target.",
                    path.display(),
                    block,
                    issue.step_index,
                    issue.key,
                    issue.action,
                    hint,
                )
            }),
    );
    if flow.flow.seed.is_some() {
        warnings.push(format!(
            "{}: `[flow] seed` is ignored. To replay a run's fake data, pass its seed to \
             `golem run --seed`, or to MCP `session_open(seed)`.",
            path.display()
        ));
    }
    warnings.extend(
        golem_parser::validation::lint_push_notification_phys(flow)
            .into_iter()
            .map(|issue| {
                let block = issue.block_name.as_deref().unwrap_or("<unnamed>");
                format!(
                    "{}:{}::{} `push_notification` (app=`{}`) targets an app \
                     that may run on physical hardware. The action is sim/emu-\
                     only on both platforms and will error at runtime there. \
                     Branch on `_hardware` and use `*_http` to your APNS/FCM \
                     backend for phys delivery. See docs/actions-reference.md §push_notification.",
                    path.display(),
                    block,
                    issue.step_index,
                    issue.app_name,
                )
            }),
    );
    warnings.extend(
        golem_parser::validation::lint_duplicate_branch_arms(flow)
            .into_iter()
            .map(|issue| {
                format!(
                    "{}:{}: branch arms {} and {} are the same ({}), so arm {} never wins",
                    path.display(),
                    issue.block_name.as_deref().unwrap_or("<unnamed>"),
                    issue.first,
                    issue.second,
                    issue.condition,
                    issue.second,
                )
            }),
    );
    warnings
}

/// For each unique slot shape across all FlowRuns, count how many devices
/// in the plan-time snapshot match that shape. Emit one pre-formatted line
/// per shape: `<shape> — <n> device(s) (<booted> booted[, <shutdown>
/// shutdown][, <physical> physical])`.
///
/// **Semantics note:** the total count is *eligible* devices, not
/// *concurrently-usable* devices. A shutdown sim counts once but only
/// becomes usable once booted; physical devices are each single-user. The
/// scheduler's parallel capacity is therefore bounded by booted + any
/// boot-on-demand budget — not by this total. Read the line as "plan saw N
/// matching devices" not "N flows can run in parallel".
fn compute_device_availability(flow_runs: &[FlowRun], snapshot: &[DeviceInfo]) -> Vec<String> {
    use std::collections::HashSet;

    // Collect unique slot shapes (one per DeviceSlot, deduped by signature).
    let mut seen: HashSet<String> = HashSet::new();
    let mut shapes: Vec<&DeviceSlot> = Vec::new();
    for run in flow_runs {
        for slot in &run.slots {
            let sig = slot_signature(slot);
            if seen.insert(sig) {
                shapes.push(slot);
            }
        }
    }

    shapes
        .iter()
        .map(|slot| {
            let matches: Vec<&DeviceInfo> = snapshot
                .iter()
                .filter(|d| device_matches_slot(d, slot))
                .collect();
            let booted = matches
                .iter()
                .filter(|d| d.state == golem_devices::DeviceState::Booted)
                .count();
            let shutdown = matches
                .iter()
                .filter(|d| d.state == golem_devices::DeviceState::Shutdown)
                .count();
            let physical = matches.iter().filter(|d| d.physical).count();
            let label = shape_label(slot);
            let mut parts = vec![format!("{} booted", booted)];
            if shutdown > 0 {
                parts.push(format!("{shutdown} shutdown"));
            }
            if physical > 0 {
                parts.push(format!("{physical} physical"));
            }
            format!(
                "{label} — {n} device(s) ({details})",
                n = matches.len(),
                details = parts.join(", "),
            )
        })
        .collect()
}

fn slot_signature(slot: &DeviceSlot) -> String {
    format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        slot.platform,
        slot.os_version,
        slot.device_type,
        slot.physical,
        slot.name,
        slot.playstore,
        slot.accessibility_label,
        slot.booted,
    )
}

/// Render a slot's shape-only label: `platform/version/type/physical/name`.
/// Excludes `apps`. Used for availability counts where apps are irrelevant.
pub fn shape_label(slot: &DeviceSlot) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(match slot.platform {
        Some(p) => p.to_string(),
        None => "any-platform".to_string(),
    });
    if let Some(spec) = &slot.os_version {
        match spec {
            OsVersionSpec::Exact { major, .. } => parts.push(format!("v{major}")),
            OsVersionSpec::Minimum { major, .. } => parts.push(format!("v{major}+")),
            OsVersionSpec::Latest { count, .. } => parts.push(if *count > 1 {
                format!("latest:{count}")
            } else {
                "latest".to_string()
            }),
        }
    }
    if let Some(t) = &slot.device_type {
        parts.push(t.to_string());
    }
    if let Some(phys) = slot.physical {
        parts.push(if phys {
            "physical".into()
        } else {
            "sim".into()
        });
    }
    if let Some(n) = &slot.name {
        parts.push(format!("name={n}"));
    }
    if slot.booted == Some(true) {
        parts.push("booted".into());
    }
    parts.join("/")
}

/// Render a slot's full label: shape + `apps=[...]` suffix.
/// Used for flow-run summary lines where apps matter.
pub fn describe_slot(slot: &DeviceSlot) -> String {
    let shape = shape_label(slot);
    let apps = if slot.apps.is_empty() {
        "no apps".to_string()
    } else {
        format!("apps=[{}]", slot.apps.join(","))
    };
    format!("{shape} {apps}")
}

/// Check whether a snapshot device satisfies a slot's requirements.
///
/// Used at plan time for availability counts and at execute time by the
/// scheduler's device picker (`find_available_device` in `golem-cli`) so
/// both paths agree on what "a device matching this slot" means.
///
/// Matched fields: `platform`, `os_version` (Exact = equal major; Minimum
/// = ≥ major; Latest = any — already expanded upstream), `device_type`,
/// `physical`, `name`. `playstore` and `accessibility_label` are not on
/// `DeviceInfo`, so we accept any device when those are set — companion
/// or runtime checks handle them.
pub fn device_matches_slot(device: &DeviceInfo, slot: &DeviceSlot) -> bool {
    if let Some(p) = slot.platform {
        if device.platform != p {
            return false;
        }
    }
    match &slot.os_version {
        Some(OsVersionSpec::Exact { major, .. }) => {
            if device.os_major != *major {
                return false;
            }
        }
        Some(OsVersionSpec::Minimum { major, .. }) => {
            if device.os_major < *major {
                return false;
            }
        }
        Some(OsVersionSpec::Latest { .. }) | None => {}
    }
    if let Some(dt) = &slot.device_type {
        if &device.device_type != dt {
            return false;
        }
    }
    if let Some(phys) = slot.physical {
        if device.physical != phys {
            return false;
        }
    }
    if let Some(n) = &slot.name {
        if &device.name != n {
            return false;
        }
    }
    if let Some(want_booted) = slot.booted {
        let is_booted = device.state == golem_devices::DeviceState::Booted;
        if is_booted != want_booted {
            return false;
        }
    }
    true
}

/// Discover devices from both platforms. Best-effort — errors are soft,
/// treated as "platform has no devices". Used for `:latest:N` version
/// expansion and for knowing available major versions; we do NOT pin UDIDs.
async fn device_snapshot() -> Vec<DeviceInfo> {
    let mut all = golem_devices::ios::discover_ios_devices()
        .await
        .unwrap_or_default();
    if let Ok(android) = golem_devices::android::discover_android_devices().await {
        all.extend(android);
    }
    all
}

/// Copy any field the flow app left unset from a project entry. Flow values
/// always win; the project fills gaps only. Shared by [`merge_project_apps`]
/// (matches by `name`) and [`resolve_app_profiles`] (matches by
/// `(name, profile)`).
fn fill_app_from_project(flow_app: &mut AppConfig, proj: &ProjectAppConfig) {
    if flow_app.bundle.is_none() {
        flow_app.bundle = proj.bundle.clone();
    }
    if flow_app.install_script.is_none() {
        flow_app.install_script = proj.install_script.clone();
    }
    if flow_app.install_timeout_ms.is_none() {
        flow_app.install_timeout_ms = proj.install_timeout_ms;
    }
    if flow_app.devices.is_empty() {
        flow_app.devices = proj.devices.clone();
    }
    if flow_app.install_env.is_none() {
        flow_app.install_env = proj.install_env.clone();
    }
}

/// Synthesize a flow `AppConfig` from a project-only entry (an app defined in
/// `golem.toml [[apps]]` but not restated in the flow).
fn app_from_project(proj: &ProjectAppConfig) -> AppConfig {
    AppConfig {
        name: proj.name.clone(),
        bundle: proj.bundle.clone(),
        devices: proj.devices.clone(),
        install_script: proj.install_script.clone(),
        install_timeout_ms: proj.install_timeout_ms,
        install_env: proj.install_env.clone(),
        profile: proj.profile.clone(),
        // Launch-time permissions are a flow-app concept; project-only apps
        // don't define them.
        permissions: Default::default(),
    }
}

/// Fill in missing flow-level app fields from the matching project-level
/// `[[apps]]` entry by name. Flow values always win; project fills gaps only.
pub fn merge_project_apps(flow: &mut FlowFile, project_apps: &[ProjectAppConfig]) {
    for flow_app in &mut flow.flow.apps {
        if let Some(proj) = project_apps.iter().find(|p| p.name == flow_app.name) {
            fill_app_from_project(flow_app, proj);
        }
    }
}

/// Does any flow or project entry exist for this exact `(name, profile)` key?
fn key_exists(
    flow_apps: &[AppConfig],
    project_apps: &[ProjectAppConfig],
    name: &str,
    profile: Option<&str>,
) -> bool {
    flow_apps
        .iter()
        .any(|a| a.name == name && a.profile.as_deref() == profile)
        || project_apps
            .iter()
            .any(|p| p.name == name && p.profile.as_deref() == profile)
}

/// Set a profile entry's `devices` and `permissions` from the first entry
/// that has them: the flow's profile entry, the flow's default, the
/// project's profile entry, the project's default. Unlike the build fields,
/// these describe the test, and a flow sets them for itself, so they carry
/// across profiles and the flow's come first.
fn carry_test_settings(
    merged: &mut AppConfig,
    flow_apps: &[AppConfig],
    project_apps: &[ProjectAppConfig],
    name: &str,
    profile: Option<&str>,
) {
    let flow_entry = |p: Option<&str>| {
        flow_apps
            .iter()
            .find(|a| a.name == name && a.profile.as_deref() == p)
    };
    let proj_entry = |p: Option<&str>| {
        project_apps
            .iter()
            .find(|a| a.name == name && a.profile.as_deref() == p)
    };
    let devices = [
        flow_entry(profile).map(|a| &a.devices),
        flow_entry(None).map(|a| &a.devices),
        proj_entry(profile).map(|a| &a.devices),
        proj_entry(None).map(|a| &a.devices),
    ]
    .into_iter()
    .flatten()
    .find(|d| !d.is_empty());
    if let Some(devices) = devices {
        merged.devices = devices.clone();
    }
    let permissions = [flow_entry(profile), flow_entry(None)]
        .into_iter()
        .flatten()
        .map(|a| &a.permissions)
        .find(|p| !p.is_empty());
    if let Some(permissions) = permissions {
        merged.permissions = permissions.clone();
    }
}

/// Error if the same `(name, profile)` key appears more than once in one
/// source — an ambiguous definition.
fn check_no_dup_keys<'a>(
    entries: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    source: &str,
) -> Result<()> {
    let mut seen: std::collections::HashSet<(String, Option<String>)> =
        std::collections::HashSet::new();
    for (name, profile) in entries {
        let key = (name.to_string(), profile.map(str::to_string));
        if !seen.insert(key) {
            let which = profile
                .map(|p| format!("profile \"{p}\""))
                .unwrap_or_else(|| "the default (profile-less) entry".to_string());
            return Err(anyhow::anyhow!(
                "duplicate app definition in {source}: \"{name}\" with {which} appears more than once"
            ));
        }
    }
    Ok(())
}

/// Resolve profile-scoped app definitions for `active_profile`, rewriting
/// `flow.flow.apps` to exactly one merged entry per referenced app name.
///
/// Two independent steps (see the plan's "merge then select"):
/// - **Merge (by key).** Entries are keyed by `(name, profile)`. For the
///   selected key, a flow entry field-merges over the project entry of the
///   *same key* (flow wins); different profile keys never merge into each
///   other.
/// - **Select (by active profile).** Per referenced name, prefer the
///   `(name, active_profile)` entry; if absent, fall back to the catch-all
///   `(name, ∅)` — by design, so this only emits an *info* note. Hard-errors
///   only when a name has neither the active-profile entry nor a catch-all.
///
/// Returns info notes (fallbacks, likely-typo) for the caller to surface.
pub fn resolve_app_profiles(
    flow: &mut FlowFile,
    project_apps: &[ProjectAppConfig],
    active_profile: Option<&str>,
) -> Result<Vec<String>> {
    check_no_dup_keys(
        flow.flow
            .apps
            .iter()
            .map(|a| (a.name.as_str(), a.profile.as_deref())),
        "flow [[flow.apps]]",
    )?;
    check_no_dup_keys(
        project_apps
            .iter()
            .map(|p| (p.name.as_str(), p.profile.as_deref())),
        "golem.toml [[apps]]",
    )?;

    // Referenced names in first-appearance order, deduped.
    let mut names: Vec<String> = Vec::new();
    for a in &flow.flow.apps {
        if !names.iter().any(|n| n == &a.name) {
            names.push(a.name.clone());
        }
    }

    let mut resolved: Vec<AppConfig> = Vec::with_capacity(names.len());
    let mut notes: Vec<String> = Vec::new();
    let mut any_profile_hit = false;

    for name in &names {
        // Select the key to use for this name.
        let use_profile: Option<&str> = match active_profile {
            Some(p) if key_exists(&flow.flow.apps, project_apps, name, Some(p)) => {
                any_profile_hit = true;
                Some(p)
            }
            Some(p) if key_exists(&flow.flow.apps, project_apps, name, None) => {
                notes.push(format!(
                    "info: app \"{name}\" has no \"{p}\" profile entry — using its default (profile-less) definition"
                ));
                None
            }
            Some(p) => {
                return Err(anyhow::anyhow!(
                    "app \"{name}\" has no \"{p}\" profile entry and no default (profile-less) entry to fall back to; \
                     add a `profile = \"{p}\"` entry for it or a profile-less one"
                ));
            }
            None if key_exists(&flow.flow.apps, project_apps, name, None) => None,
            None => {
                return Err(anyhow::anyhow!(
                    "app \"{name}\" has only profile-scoped definitions and no default (profile-less) entry; \
                     select one with `--profile <name>`"
                ));
            }
        };

        // Merge: flow entry for the chosen key, gaps filled from the project
        // entry of the same key. Project-only key → synthesize from project.
        let flow_entry = flow
            .flow
            .apps
            .iter()
            .find(|a| a.name == *name && a.profile.as_deref() == use_profile)
            .cloned();
        let proj_entry = project_apps
            .iter()
            .find(|p| p.name == *name && p.profile.as_deref() == use_profile);
        let mut merged = match flow_entry {
            Some(fe) => fe,
            None => {
                app_from_project(proj_entry.expect("key_exists guarantees a flow or project entry"))
            }
        };
        if let Some(proj) = proj_entry {
            fill_app_from_project(&mut merged, proj);
        }
        if use_profile.is_some() {
            carry_test_settings(
                &mut merged,
                &flow.flow.apps,
                project_apps,
                name,
                use_profile,
            );
        }
        resolved.push(merged);
    }

    if let Some(p) = active_profile {
        if !any_profile_hit && !names.is_empty() {
            notes.push(format!(
                "info: profile \"{p}\" matched no app definition — every app used its default. Is \"{p}\" a typo?"
            ));
        }
    }

    flow.flow.apps = resolved;
    Ok(notes)
}

/// An app as a session open sees it: every `[[apps]]` entry of its name,
/// across the flow and golem.toml.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSummary {
    pub name: String,
    /// Platforms some entry gives a bundle id for.
    pub platforms: Vec<&'static str>,
    /// Platforms some entry gives an install script for.
    pub install_script: Vec<&'static str>,
    /// Its profiles, in file order.
    pub profiles: Vec<String>,
    /// Whether it has an entry with no profile.
    pub default: bool,
}

impl AppSummary {
    /// Whether an open with `profile` finds an entry for this app.
    pub fn has(&self, profile: Option<&str>) -> bool {
        match profile {
            Some(p) => self.profiles.iter().any(|q| q == p),
            None => self.default,
        }
    }

    /// `eas, staging`, or `none`.
    pub fn profile_list(&self) -> String {
        if self.profiles.is_empty() {
            "none".to_string()
        } else {
            self.profiles.join(", ")
        }
    }
}

const PLATFORMS: [&str; 2] = ["ios", "android"];

/// An `[[apps]]` entry's name, bundle, install script and profile.
type EntryKey<'a> = (
    &'a str,
    Option<&'a golem_parser::BundleId>,
    Option<&'a golem_parser::InstallScriptValue>,
    Option<&'a str>,
);

/// The apps `names` lists (every app, flow ones first, when `None`), each
/// with what its flow and golem.toml entries give it.
pub fn summarize_apps(
    names: Option<&[String]>,
    flow_apps: &[AppConfig],
    project_apps: &[ProjectAppConfig],
) -> Vec<AppSummary> {
    let entries: Vec<EntryKey<'_>> = flow_apps
        .iter()
        .map(|a| {
            (
                a.name.as_str(),
                a.bundle.as_ref(),
                a.install_script.as_ref(),
                a.profile.as_deref(),
            )
        })
        .chain(project_apps.iter().map(|a| {
            (
                a.name.as_str(),
                a.bundle.as_ref(),
                a.install_script.as_ref(),
                a.profile.as_deref(),
            )
        }))
        .collect();
    let mut order: Vec<String> = Vec::new();
    for (name, ..) in &entries {
        if !order.iter().any(|n| n == name) {
            order.push(name.to_string());
        }
    }
    let names = names.map_or(order, <[String]>::to_vec);
    names
        .into_iter()
        .map(|name| {
            let mine: Vec<_> = entries.iter().filter(|e| e.0 == name).collect();
            let mut profiles: Vec<String> = Vec::new();
            for p in mine.iter().filter_map(|e| e.3) {
                if !profiles.iter().any(|q| q == p) {
                    profiles.push(p.to_string());
                }
            }
            AppSummary {
                platforms: PLATFORMS
                    .into_iter()
                    .filter(|p| {
                        mine.iter()
                            .any(|e| e.1.is_some_and(|b| b.for_platform(p).is_some()))
                    })
                    .collect(),
                install_script: PLATFORMS
                    .into_iter()
                    .filter(|p| {
                        mine.iter()
                            .any(|e| e.2.is_some_and(|s| s.for_platform(p).is_some()))
                    })
                    .collect(),
                default: mine.iter().any(|e| e.3.is_none()),
                profiles,
                name,
            }
        })
        .collect()
}

/// The apps the flow at `path` uses, with their profiles from the flow's
/// `[[flow.apps]]` and from golem.toml, without resolving any profile.
pub fn flow_app_summaries(
    path: &Path,
    project_apps: &[ProjectAppConfig],
) -> Result<Vec<AppSummary>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading flow file {}", path.display()))?;
    let flow =
        parse_flow(&text).with_context(|| format!("parsing flow file {}", path.display()))?;
    let mut names: Vec<String> = Vec::new();
    for a in &flow.flow.apps {
        if !names.iter().any(|n| n == &a.name) {
            names.push(a.name.clone());
        }
    }
    Ok(summarize_apps(Some(&names), &flow.flow.apps, project_apps))
}

/// `profile` must name an entry of some app the open uses, so that a
/// session never quietly falls back to another build.
pub fn check_profile_known(profile: &str, apps: &[AppSummary]) -> Result<()> {
    if apps.iter().any(|a| a.has(Some(profile))) {
        return Ok(());
    }
    let listed: Vec<String> = apps
        .iter()
        .map(|a| format!("{} ({})", a.name, a.profile_list()))
        .collect();
    anyhow::bail!(
        "unknown profile \"{profile}\"; profiles by app: {}",
        if listed.is_empty() {
            "no apps".to_string()
        } else {
            listed.join("; ")
        }
    )
}

/// One golem.toml entry per app for a session open with no flow, picked as
/// [`resolve_app_profiles`] picks for a flow: the `profile` entry, else the
/// entry with no profile, whatever the order in the file. `target` is the
/// app the open names: it must have the entry the pick needs.
pub fn pick_project_apps(
    apps: &[ProjectAppConfig],
    profile: Option<&str>,
    target: Option<&str>,
) -> Result<Vec<ProjectAppConfig>> {
    check_no_dup_keys(
        apps.iter().map(|p| (p.name.as_str(), p.profile.as_deref())),
        "golem.toml [[apps]]",
    )?;
    let summaries = summarize_apps(None, &[], apps);
    let target = target.and_then(|t| summaries.iter().find(|a| a.name == t));
    match (target, profile) {
        (Some(app), Some(p)) if !app.has(Some(p)) => anyhow::bail!(
            "app \"{}\" has no profile \"{p}\"; its profiles: {}",
            app.name,
            app.profile_list()
        ),
        (Some(app), None) if !app.has(None) => anyhow::bail!(
            "app \"{}\" has only profile entries ({}); open it with one of them as profile",
            app.name,
            app.profile_list()
        ),
        (None, Some(p)) => check_profile_known(p, &summaries)?,
        _ => {}
    }
    Ok(summaries
        .iter()
        .filter_map(|s| {
            let key = if s.has(profile) { profile } else { None };
            let entry = |p: Option<&str>| {
                apps.iter()
                    .find(|a| a.name == s.name && a.profile.as_deref() == p)
            };
            let mut picked = entry(key).cloned()?;
            if picked.devices.is_empty() {
                if let Some(default) = entry(None) {
                    picked.devices = default.devices.clone();
                }
            }
            Some(picked)
        })
        .collect())
}

mod expand;

use expand::expand_flow;
#[cfg(test)]
use expand::{
    cover_and_union, default_any_booted_requirements, expand_app_requirements,
    expand_hardware_entries, expand_jit, expand_os_pairs, expand_type_entries,
    reduce_app_reqs_via_cover, slot_compatible_with, union_requirements, AppRequirement,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_flow(dir: &Path, name: &str, contents: &str) -> PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).expect("create() SHALL succeed");
        f.write_all(contents.as_bytes())
            .expect("value SHALL be present");
        path
    }

    fn project_app(name: &str, bundle: &str, script: Option<&str>) -> ProjectAppConfig {
        ProjectAppConfig {
            dev_server: None,
            dev_server_env: None,
            updates: None,
            updates_port: None,
            name: name.into(),
            bundle: Some(bundle.into()),
            devices: Vec::new(),
            install_script: script.map(|s| golem_parser::InstallScriptValue::Single(s.into())),
            install_timeout_ms: None,
            install_env: None,
            profile: None,
        }
    }

    /// The lint is only worth having if its text reaches the user, and the
    /// wiring is the half that has historically gone missing — `validate_flow`
    /// still has no caller at all. Drive `lint_warnings_for`, not the lint
    /// function, so a dropped `warnings.extend` fails here.
    #[test]
    fn lint_warnings_name_a_misspelled_step_field() {
        let flow = golem_parser::parse_flow(
            r#"
[flow]
name = "typo"

[[block]]
name = "b"

[[block.steps]]
action = "tap"
on_text = "Save"
on_indx = 2
"#,
        )
        .expect("fixture SHALL parse");

        let warnings = lint_warnings_for(Path::new("flows/typo.test.toml"), &flow);
        assert_eq!(warnings.len(), 1, "expected one warning, got {warnings:?}");
        let w = &warnings[0];
        for needle in [
            "flows/typo.test.toml",
            "`on_indx`",
            "did you mean `on_index`?",
            "matches the first",
        ] {
            assert!(w.contains(needle), "warning SHALL contain {needle:?}: {w}");
        }
    }

    #[test]
    fn lint_warnings_say_a_flow_seed_is_ignored() {
        let flow = golem_parser::parse_flow(
            "[flow]\nname = \"s\"\nseed = 42\n\n[[block]]\nname = \"b\"\nsteps = [{ action = \"tap\", on_text = \"Go\" }]\n",
        )
        .expect("a flow with a seed SHALL still parse");
        let warnings = lint_warnings_for(Path::new("flows/s.test.toml"), &flow);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("`[flow] seed` is ignored"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("--seed"), "{warnings:?}");
    }

    #[test]
    fn a_run_flow_file_that_does_not_exist_fails_the_check() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("child.test.toml"), "[flow]\nname = \"c\"\n")
            .expect("child");
        let flow = |child: &str| {
            format!(
                "[flow]\nname = \"p\"\n\n[[flow.apps]]\nname = \"app\"\nbundle = \"com.acme\"\n\
                 devices = [{{ os = \"android:latest\" }}]\n\n[[block]]\nname = \"sub\"\nrun_flow = \"{child}\"\n"
            )
        };
        let path = dir.path().join("parent.test.toml");
        check_flow_text(&flow("child.test.toml"), &path, dir.path()).expect("the child exists");
        let err = check_flow_text(&flow("gone.test.toml"), &path, dir.path())
            .expect_err("the child is missing");
        assert!(
            err.to_string()
                .contains("Block 'sub': run_flow file 'gone.test.toml' does not exist"),
            "{err:#}"
        );
    }

    #[test]
    fn a_load_mixin_in_the_teardown_expands_into_the_mixin_steps() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("__mixins__")).expect("mixins");
        std::fs::write(
            dir.path().join("__mixins__/logout.toml"),
            "[[step]]\naction = \"tap\"\non_text = \"${button}\"\n\n[[step]]\naction = \"assert_visible\"\non_text = \"Signed out\"\n",
        )
        .expect("mixin");
        let flow = |mixin: &str| {
            format!(
                "[flow]\nname = \"t\"\n\n[[block]]\nname = \"main\"\nsteps = [{{ action = \"tap\", on_text = \"Go\" }}]\n\n\
                 [[teardown]]\nsteps = [{{ action = \"load_mixin\", mixin = \"{mixin}\", vars = {{ button = \"Log out\" }} }}]\n"
            )
        };
        let path = dir.path().join("t.test.toml");
        let (parsed, _) =
            prepare_flow(&flow("logout"), &path, &[], None, dir.path(), None).expect("prepare");
        let steps: Vec<(&str, Option<&str>)> = parsed.teardown[0]
            .steps
            .iter()
            .map(|s| (s.action.as_str(), s.on_text.as_deref()))
            .collect();
        assert_eq!(
            steps,
            vec![
                ("tap", Some("Log out")),
                ("assert_visible", Some("Signed out"))
            ],
            "the teardown SHALL run the mixin's steps with its vars"
        );
        let err = prepare_flow(&flow("gone"), &path, &[], None, dir.path(), None)
            .expect_err("a missing mixin SHALL fail before a device boots");
        assert!(format!("{err:#}").contains("teardown"), "{err:#}");
    }

    /// A correct flow must stay silent — a lint that cries wolf on the
    /// parameters actions really take is worse than the typo it hunts.
    #[test]
    fn lint_warnings_stay_quiet_on_real_parameters() {
        let flow = golem_parser::parse_flow(
            r#"
[flow]
name = "clean"

[[block]]
name = "b"

[[block.steps]]
action = "get_http"
url = "https://example.com"
extract = { id = "$.id" }

[[block.steps]]
action = "tap"
on_text = "Save"
on_index = 2
"#,
        )
        .expect("fixture SHALL parse");

        assert!(
            lint_warnings_for(Path::new("flows/clean.test.toml"), &flow).is_empty(),
            "a correct flow SHALL produce no lint warnings"
        );
    }

    /// A flow that cannot produce a meaningful run is rejected before any
    /// device work, and takes only itself down — the rest of the suite still
    /// plans, the way an unparseable file already behaves.
    #[tokio::test]
    async fn plan_rejects_a_structurally_invalid_flow_without_failing_the_suite() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let bad = write_flow(
            tmp.path(),
            "bad.test.toml",
            r#"
[flow]
name = "bad"

[[flow.apps]]
name = "app"
bundle = "com.example.app"
[[flow.apps.devices]]
os = "android"

[[block]]
name = "b"

[[block.steps]]
action = "taap"

[[block.branch]]
if_visible = "X"
goto = "nowhere"
"#,
        );
        let good = write_flow(
            tmp.path(),
            "good.test.toml",
            r#"
[flow]
name = "good"

[[flow.apps]]
name = "app"
bundle = "com.example.app"
[[flow.apps.devices]]
os = "android"

[[block]]
name = "b"

[[block.steps]]
action = "tap"
on_text = "Submit"
"#,
        );

        let suite = plan(
            &[bad.clone(), good.clone()],
            &[],
            tmp.path(),
            None,
            None,
            1,
            None,
            true,
        )
        .await
        .expect("plan SHALL NOT error on an invalid flow");

        assert_eq!(
            suite.parse_failures.len(),
            1,
            "only the invalid flow SHALL fail: {:?}",
            suite.parse_failures
        );
        let failure = &suite.parse_failures[0];
        assert_eq!(failure.path, bad);
        for needle in ["2 validation errors", "taap", "nowhere"] {
            assert!(
                failure.error.contains(needle),
                "the failure SHALL name what is wrong ({needle:?}): {}",
                failure.error
            );
        }
        assert!(
            suite.flows.iter().any(|f| f.path == good),
            "the valid flow SHALL still plan"
        );
    }

    /// The over-strictness guard for wiring `validate_flow` in.
    ///
    /// Its checks had never gated a run, so nothing had ever confirmed they
    /// agree with the flows people write — and they did not: `KNOWN_ACTIONS`
    /// was 27 actions behind until #229. This runs the real merged, expanded
    /// flow through the real check, which is what the plan path now does.
    #[test]
    fn every_checked_in_flow_passes_validation_after_merge_and_expansion() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("golem-orchestrator has a parent directory")
            .to_path_buf();
        let listed = std::process::Command::new("git")
            .args(["ls-files", "-z", "--", "*.test.toml"])
            .current_dir(&root)
            .output()
            .expect("git ls-files SHALL run inside the repo");
        let project_defaults = golem_parser::config::load_project_config(&root)
            .ok()
            .flatten();

        let mut problems = Vec::new();
        let mut checked = 0;
        for rel in String::from_utf8_lossy(&listed.stdout)
            .split('\0')
            .filter(|p| !p.is_empty())
        {
            let path = root.join(rel);
            // `project_apps` is empty on purpose: a flow that needs golem.toml's
            // [[apps]] to validate would be asserting the fixture, not the check.
            let Ok((flow, _)) = parse_one(&path, &[], project_defaults.as_ref(), &root, None)
            else {
                continue; // parse/mixin failures are a different path
            };
            checked += 1;
            for err in golem_parser::validation::validate_flow(&flow) {
                problems.push(format!("{rel}: {:?} — {}", err.kind, err.message));
            }
        }

        assert!(checked >= 20, "expected the e2e corpus, merged {checked}");
        assert!(
            problems.is_empty(),
            "checked-in flows SHALL pass the validation the plan now enforces:\n{}",
            problems.join("\n")
        );
    }

    // golem.toml's [vars] / [options] / [[teardown]] reach every parsed flow.
    // Wired here, at the one place flows are parsed, so the direct and daemon
    // paths can't diverge (#115 — the merge existed but nothing called it).
    #[tokio::test]
    async fn plan_merges_project_config_into_every_flow() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        write_flow(
            tmp.path(),
            "golem.toml",
            r#"
            [vars]
            base_url = "https://project.example"
            shared = "from-project"

            [options]
            step_timeout = 1234

            [[teardown]]
            steps = [ { action = "bash", run = "cleanup.sh" } ]
        "#,
        );
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [flow.vars]
            shared = "from-flow"
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = "ios"
        "#,
        );

        let suite = plan(&[flow], &[], tmp.path(), None, None, 1, None, true)
            .await
            .expect("plan() SHALL succeed");
        let parsed = &suite.flows[0].flow;

        assert_eq!(
            parsed.flow.vars.get("base_url").map(String::as_str),
            Some("https://project.example"),
            "a project var SHALL reach the flow"
        );
        assert_eq!(
            parsed.flow.vars.get("shared").map(String::as_str),
            Some("from-flow"),
            "a flow var SHALL win over the project's"
        );
        assert_eq!(
            parsed.flow.options.as_ref().and_then(|o| o.step_timeout),
            Some(1234),
            "a project option SHALL reach the flow"
        );
        assert_eq!(
            parsed.teardown.len(),
            1,
            "the project teardown SHALL be appended to the flow"
        );
    }

    // A flow states its own value for an option the project also sets: the
    // flow wins, and the project's other options still apply.
    #[tokio::test]
    async fn plan_lets_a_flow_override_one_project_option_without_losing_the_rest() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        write_flow(
            tmp.path(),
            "golem.toml",
            r#"
            [options]
            step_timeout = 1234
            record = true
        "#,
        );
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [flow.options]
            step_timeout = 99
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = "ios"
        "#,
        );

        let suite = plan(&[flow], &[], tmp.path(), None, None, 1, None, true)
            .await
            .expect("plan() SHALL succeed");
        let opts = suite.flows[0]
            .flow
            .flow
            .options
            .as_ref()
            .expect("merged options SHALL be present");

        assert_eq!(opts.step_timeout, Some(99), "the flow's option SHALL win");
        assert_eq!(
            opts.record,
            Some(true),
            "an option the flow doesn't state SHALL still come from the project"
        );
    }

    // --repeat fan-out: every FlowRun replicated N times, each tagged
    // with its repeat_index. Coverage groups are cloned per replica so
    // smart/one progress stays per-run (each repeat is its own
    // independent execution for flake comparison).
    #[tokio::test]
    async fn plan_repeat_fans_out_flow_runs() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = "ios"
        "#,
        );
        let apps = vec![project_app("app", "com.app", Some("scripts/i.sh"))];

        let single = plan(
            std::slice::from_ref(&flow),
            &apps,
            tmp.path(),
            None,
            None,
            1,
            None,
            true,
        )
        .await
        .expect("async operation SHALL succeed");
        let base_runs = single.flow_runs.len();
        assert!(
            base_runs > 0,
            "preflight: single-run plan SHALL emit at least one FlowRun"
        );

        let repeated = plan(&[flow], &apps, tmp.path(), None, None, 3, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(
            repeated.flow_runs.len(),
            base_runs * 3,
            "repeat=3 SHALL emit 3× as many FlowRuns",
        );

        // repeat_index spread: 0..3, each appearing `base_runs` times.
        let mut counts = [0usize; 3];
        for r in &repeated.flow_runs {
            assert!((r.repeat_index as usize) < 3, "repeat_index in range");
            counts[r.repeat_index as usize] += 1;
        }
        assert_eq!(counts, [base_runs; 3]);
    }

    #[tokio::test]
    async fn plan_repeat_clones_coverage_groups() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        // `coverage = "smart"` ensures a coverage group is emitted.
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [flow.options]
            coverage = "smart"
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = "ios:latest"
        "#,
        );
        let apps = vec![project_app("app", "com.app", Some("scripts/i.sh"))];

        let single = plan(
            std::slice::from_ref(&flow),
            &apps,
            tmp.path(),
            None,
            None,
            1,
            None,
            true,
        )
        .await
        .expect("async operation SHALL succeed");
        let base_groups = single.coverage_groups.len();
        assert!(base_groups > 0, "a smart-coverage flow SHALL emit a group");

        let repeated = plan(&[flow], &apps, tmp.path(), None, None, 3, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(
            repeated.coverage_groups.len(),
            base_groups * 3,
            "each repeat batch SHALL get its own coverage groups so smart/one progress is per-run",
        );

        // Each FlowRun's `coverage_group` index should land inside its
        // own batch's group range — i.e. groups grow by `base_groups`
        // per repeat index.
        for r in &repeated.flow_runs {
            if let Some(g) = r.coverage_group {
                let batch_start = r.repeat_index as usize * base_groups;
                let batch_end = batch_start + base_groups;
                assert!(
                    g >= batch_start && g < batch_end,
                    "FlowRun repeat={} coverage_group={} SHALL land in [{batch_start},{batch_end})",
                    r.repeat_index,
                    g,
                );
            }
        }
    }

    #[tokio::test]
    async fn plan_single_app_single_ios_run() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = "ios"
        "#,
        );
        let apps = vec![project_app("app", "com.app", Some("scripts/i.sh"))];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(suite.flow_runs.len(), 1);
        assert_eq!(suite.flow_runs[0].slots.len(), 1);
        assert_eq!(suite.flow_runs[0].slots[0].platform, Some(Platform::Ios));
        assert!(
            suite.flow_runs[0].slots[0].os_version.is_none(),
            "'os = \"ios\"' alone SHALL have no specific version requirement"
        );
        assert_eq!(suite.flow_runs[0].slots[0].apps, vec!["app".to_string()]);
    }

    // A stub plan is device-free: it plans against an empty snapshot, never
    // the host's real devices. A `coverage = "min"` flow whose requested
    // shape the host lacks would otherwise trip the plan-time feasibility
    // check; under stub the empty snapshot takes the abstract-fallback
    // branch, so this SHALL yield an abstract FlowRun on any host.
    #[tokio::test]
    async fn plan_stub_ignores_host_snapshot() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [flow.options]
            coverage = "min"
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = "android:latest"
            type = "phone"
        "#,
        );
        let apps = vec![project_app("app", "com.app", None)];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("stub plan SHALL succeed device-free regardless of host");
        assert_eq!(
            suite.flow_runs.len(),
            1,
            "stub plan SHALL emit one abstract FlowRun for the android:latest slot"
        );
        assert_eq!(
            suite.flow_runs[0].slots[0].platform,
            Some(Platform::Android)
        );
    }

    #[tokio::test]
    async fn plan_ios_18_exact_version_captured() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = "ios:18"
        "#,
        );
        let apps = vec![project_app("app", "com.app", None)];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(suite.flow_runs.len(), 1);
        let spec = suite.flow_runs[0].slots[0]
            .os_version
            .as_ref()
            .expect("as_ref() SHALL succeed");
        assert!(
            matches!(spec, OsVersionSpec::Exact { major: 18, .. }),
            "os = \"ios:18\" SHALL populate os_version with Exact(18)"
        );
    }

    #[tokio::test]
    async fn plan_os_list_fans_out_per_version() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = ["ios:18", "ios:26"]
        "#,
        );
        let apps = vec![project_app("app", "com.app", None)];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(
            suite.flow_runs.len(),
            2,
            "os list of 2 entries SHALL produce 2 FlowRuns"
        );
    }

    #[tokio::test]
    async fn plan_type_list_fans_out() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = "ios"
            type = ["phone", "tablet"]
        "#,
        );
        let apps = vec![project_app("app", "com.app", None)];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(suite.flow_runs.len(), 2);
        let mut types: Vec<_> = suite
            .flow_runs
            .iter()
            .map(|r| r.slots[0].device_type.expect("value SHALL be present"))
            .collect();
        types.sort_by_key(|t| t.to_string());
        assert_eq!(types, vec![DeviceType::Phone, DeviceType::Tablet]);
    }

    #[tokio::test]
    async fn plan_two_apps_same_constraint_share_slot() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "a"
            [[flow.apps.devices]]
            os = "ios"
            [[flow.apps]]
            name = "b"
            [[flow.apps.devices]]
            os = "ios"
        "#,
        );
        let apps = vec![
            project_app("a", "com.a", None),
            project_app("b", "com.b", None),
        ];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(suite.flow_runs.len(), 1);
        assert_eq!(
            suite.flow_runs[0].slots.len(),
            1,
            "apps with identical constraints SHALL share a slot"
        );
        let mut slot_apps = suite.flow_runs[0].slots[0].apps.clone();
        slot_apps.sort();
        assert_eq!(slot_apps, vec!["a".to_string(), "b".to_string()]);
    }

    #[tokio::test]
    async fn plan_two_apps_different_platforms_produce_two_slots() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "client"
            [[flow.apps.devices]]
            os = "ios"
            [[flow.apps]]
            name = "supplier"
            [[flow.apps.devices]]
            os = "android"
        "#,
        );
        let apps = vec![
            project_app("client", "com.c", None),
            project_app("supplier", "com.s", None),
        ];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(
            suite.flow_runs.len(),
            1,
            "chat-test pattern SHALL emit one FlowRun (not two)"
        );
        assert_eq!(
            suite.flow_runs[0].slots.len(),
            2,
            "incompatible per-app constraints SHALL produce separate slots"
        );
    }

    #[tokio::test]
    async fn plan_client_multi_version_supplier_single_platform() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "client"
            [[flow.apps.devices]]
            os = ["ios:18", "ios:26"]
            [[flow.apps]]
            name = "supplier"
            [[flow.apps.devices]]
            os = "android"
        "#,
        );
        let apps = vec![
            project_app("client", "com.c", None),
            project_app("supplier", "com.s", None),
        ];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(
            suite.flow_runs.len(),
            2,
            "client coverage fan-out SHALL produce 2 FlowRuns"
        );
        for run in &suite.flow_runs {
            assert_eq!(
                run.slots.len(),
                2,
                "each FlowRun SHALL coordinate client + supplier slots"
            );
        }
    }

    #[tokio::test]
    async fn plan_platform_override_forces_single_platform() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "app"
            [[flow.apps.devices]]
            os = "ios"
            [[flow.apps.devices]]
            os = "android"
        "#,
        );
        let apps = vec![project_app("app", "com.app", None)];
        let suite = plan(
            &[flow],
            &apps,
            tmp.path(),
            Some(Platform::Android),
            None,
            1,
            None,
            true,
        )
        .await
        .expect("async operation SHALL succeed");
        for run in &suite.flow_runs {
            for slot in &run.slots {
                assert_eq!(
                    slot.platform,
                    Some(Platform::Android),
                    "platform override SHALL force every slot to the chosen platform"
                );
            }
        }
    }

    #[tokio::test]
    async fn plan_merges_project_bundle_when_flow_omits() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "a"
            [[flow.apps.devices]]
            os = "ios"
        "#,
        );
        let apps = vec![project_app(
            "a",
            "com.example.project.a",
            Some("scripts/a.sh"),
        )];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        let app = &suite.flows[0].flow.flow.apps[0];
        assert_eq!(app.bundle, Some("com.example.project.a".into()));
    }

    #[tokio::test]
    async fn plan_drops_unreferenced_project_apps() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "b"
            [[flow.apps.devices]]
            os = "ios"
        "#,
        );
        let apps = vec![
            project_app("a", "com.a", Some("scripts/a.sh")),
            project_app("b", "com.b", Some("scripts/b.sh")),
        ];
        let suite = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        let bundles: Vec<_> = suite
            .install_matrix
            .iter()
            .map(|e| e.bundle_id.clone())
            .collect();
        assert_eq!(bundles, vec!["com.b".to_string()]);
    }

    // A browser-free suite plans without ever consulting the host for a
    // browser — Chrome is a dependency of the flows that ask for it, not of
    // golem. `stub` keeps the plan device-free so this holds on any host.
    #[tokio::test]
    async fn plan_does_not_preflight_browser_for_mobile_only_flows() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "mobile.test.toml",
            r#"
            [flow]
            name = "mobile"
            [[flow.apps]]
            name = "a"
            [[flow.apps.devices]]
            os = "ios"
            [[block]]
            steps = [{ action = "tap", on_text = "Login" }]
        "#,
        );
        let apps = vec![project_app("a", "com.a", None)];
        plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect("a mobile-only suite SHALL plan without a browser");
    }

    // Without the `browser` feature a browse_* suite is rejected at plan time,
    // before any device is booted, and as a HOST failure — the flow is fine,
    // this build just can't serve it.
    #[cfg(not(feature = "browser"))]
    #[tokio::test]
    async fn plan_rejects_browser_flows_when_built_without_support() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "web.test.toml",
            r#"
            [flow]
            name = "web"
            [[flow.apps]]
            name = "a"
            [[flow.apps.devices]]
            os = "ios"
            [[block]]
            steps = [{ action = "browse_navigate", url = "https://example.com" }]
        "#,
        );
        let apps = vec![project_app("a", "com.a", None)];
        let e = plan(&[flow], &apps, tmp.path(), None, None, 1, None, true)
            .await
            .expect_err("a browse_* suite SHALL fail preflight without browser support");
        assert_eq!(
            golem_events::extract_code(&e),
            Some(golem_events::FailureCode::HostBrowserUnsupported),
            "SHALL be a host failure, not a parse failure"
        );
    }

    #[tokio::test]
    async fn plan_bad_flow_moves_to_parse_failures_not_error() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let good = write_flow(
            tmp.path(),
            "good.test.toml",
            r#"
            [flow]
            name = "good"
            [[flow.apps]]
            name = "a"
            [[flow.apps.devices]]
            os = "ios"
        "#,
        );
        let missing = tmp.path().join("does-not-exist.test.toml");
        let bad_syntax = write_flow(tmp.path(), "bad.test.toml", "this is not [[[valid toml");
        let apps = vec![project_app("a", "com.a", None)];
        let suite = plan(
            &[good, missing.clone(), bad_syntax.clone()],
            &apps,
            tmp.path(),
            None,
            None,
            1,
            None,
            true,
        )
        .await
        .expect("plan SHALL succeed even when some files fail to parse");
        assert_eq!(suite.flows.len(), 1, "only the parseable flow SHALL remain");
        assert_eq!(
            suite.parse_failures.len(),
            2,
            "both the missing file and the bad-syntax file SHALL be in parse_failures",
        );
        let paths: Vec<_> = suite
            .parse_failures
            .iter()
            .map(|f| f.path.clone())
            .collect();
        assert!(paths.contains(&missing));
        assert!(paths.contains(&bad_syntax));
    }

    #[tokio::test]
    async fn plan_flow_only_install_script_still_in_matrix() {
        let tmp = TempDir::new().expect("new() SHALL succeed");
        let flow = write_flow(
            tmp.path(),
            "f.test.toml",
            r#"
            [flow]
            name = "f"
            [[flow.apps]]
            name = "a"
            bundle = "com.example.flow.a"
            install_script = "scripts/flow-only.sh"
            [[flow.apps.devices]]
            os = "ios"
        "#,
        );
        let suite = plan(&[flow], &[], tmp.path(), None, None, 1, None, true)
            .await
            .expect("async operation SHALL succeed");
        assert_eq!(suite.install_matrix.len(), 1);
        assert!(suite.install_matrix[0]
            .script_path
            .ends_with("scripts/flow-only.sh"));
    }

    // ---------------------------------------------------------------
    // Tick-box model — direct tests with injected snapshots.
    //
    // These exercise `expand_app_requirements` and `expand_min` without
    // going through the public `plan()` entry point, so we can control
    // the device snapshot and keep tests deterministic regardless of
    // the host's actual simulators.
    // ---------------------------------------------------------------

    fn mk_device(
        name: &str,
        udid: &str,
        platform: Platform,
        major: u32,
        dt: DeviceType,
        booted: bool,
    ) -> DeviceInfo {
        DeviceInfo {
            name: name.into(),
            udid: udid.into(),
            platform,
            device_type: dt,
            os_major: major,
            os_version: format!("{major}.0"),
            state: if booted {
                DeviceState::Booted
            } else {
                DeviceState::Shutdown
            },
            physical: false,
            playstore: false,
            screen_width: None,
            screen_height: None,
            screen_scale: None,
            last_booted: None,
            runtime_id: None,
            device_type_id: None,
        }
    }

    fn mk_app_with_devices(name: &str, devices: Vec<golem_parser::DeviceConstraint>) -> AppConfig {
        AppConfig {
            name: name.into(),
            bundle: Some(format!("com.{name}").as_str().into()),
            install_script: None,
            install_timeout_ms: None,
            install_env: None,
            profile: None,
            permissions: Default::default(),
            devices,
        }
    }

    fn dc(os: Option<Vec<&str>>, types: Option<Vec<&str>>) -> golem_parser::DeviceConstraint {
        use golem_parser::{DeviceConstraint, StringOrVec};
        DeviceConstraint {
            os: os.map(|v| {
                if v.len() == 1 {
                    StringOrVec::Single(v[0].into())
                } else {
                    StringOrVec::Multiple(v.iter().map(|s| s.to_string()).collect())
                }
            }),
            device_type: types.map(|v| {
                if v.len() == 1 {
                    StringOrVec::Single(v[0].into())
                } else {
                    StringOrVec::Multiple(v.iter().map(|s| s.to_string()).collect())
                }
            }),
            name: None,
            accessibility_label: None,
            hardware: None,
            playstore: None,
            booted: None,
            expand: None,
        }
    }

    // Full strategy — Cartesian product. 2 os × 2 types = 4 boxes.
    #[test]
    fn expand_app_requirements_full_cartesian() {
        let app = mk_app_with_devices(
            "a",
            vec![dc(
                Some(vec!["ios:18", "ios:26"]),
                Some(vec!["phone", "tablet"]),
            )],
        );
        let snap: Vec<DeviceInfo> = Vec::new();
        let reqs = expand_app_requirements(&app, &snap, None, CoverageStrategy::Full)
            .expect("expand_app_requirements() SHALL succeed");
        assert_eq!(
            reqs.len(),
            4,
            "Full SHALL emit full Cartesian (2 os × 2 types = 4 boxes)"
        );
        // Every box should be fully pinned on both axes.
        for r in &reqs {
            assert!(r.os_version.is_some());
            assert!(r.device_type.is_some());
        }
    }

    // Min strategy — both axes multi-valued → partial-axis emission.
    // 2 os + 2 type = 4 partial boxes (NOT 4 fully-pinned Cartesian combos).
    #[test]
    fn expand_app_requirements_min_partial_axes() {
        let app = mk_app_with_devices(
            "a",
            vec![dc(
                Some(vec!["ios:18", "ios:26"]),
                Some(vec!["phone", "tablet"]),
            )],
        );
        let snap: Vec<DeviceInfo> = Vec::new();
        let reqs = expand_app_requirements(&app, &snap, None, CoverageStrategy::Min)
            .expect("expand_app_requirements() SHALL succeed");
        assert_eq!(reqs.len(), 4);
        // 2 os-only boxes (device_type=None) + 2 type-only boxes (os_version=None).
        let os_only = reqs
            .iter()
            .filter(|r| r.os_version.is_some() && r.device_type.is_none())
            .count();
        let type_only = reqs
            .iter()
            .filter(|r| r.os_version.is_none() && r.device_type.is_some())
            .count();
        assert_eq!(os_only, 2, "SHALL emit 2 partial os boxes");
        assert_eq!(type_only, 2, "SHALL emit 2 partial type boxes");
    }

    // Min with only one multi-valued axis → collapses to Cartesian-like (same as Full).
    #[test]
    fn expand_app_requirements_min_single_multi_axis_fully_pinned() {
        let app = mk_app_with_devices(
            "a",
            vec![dc(
                Some(vec!["ios:latest"]),      // single os
                Some(vec!["phone", "tablet"]), // 2 types
            )],
        );
        let snap = vec![mk_device(
            "iPad",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Tablet,
            true,
        )];
        let reqs = expand_app_requirements(&app, &snap, None, CoverageStrategy::Min)
            .expect("expand_app_requirements() SHALL succeed");
        assert_eq!(
            reqs.len(),
            2,
            "single-multi-axis SHALL collapse to 2 fully-pinned boxes"
        );
        for r in &reqs {
            assert!(r.os_version.is_some(), "os SHALL remain pinned");
            assert!(r.device_type.is_some(), "type SHALL remain pinned");
        }
    }

    // Responsive-design: 2 platforms × 2 types under Min → 4 partial boxes,
    // 2 devices cover all (iOS-phone + Android-tablet).
    #[test]
    fn expand_min_responsive_design_two_devices_cover_four_boxes() {
        let app = mk_app_with_devices(
            "a",
            vec![dc(
                Some(vec!["ios:latest", "android:latest"]),
                Some(vec!["phone", "tablet"]),
            )],
        );
        let snap = vec![
            mk_device("iPhone", "u1", Platform::Ios, 26, DeviceType::Phone, true),
            mk_device(
                "Pixel-tab",
                "u2",
                Platform::Android,
                34,
                DeviceType::Tablet,
                true,
            ),
        ];
        let reqs = expand_app_requirements(&app, &snap, None, CoverageStrategy::Min)
            .expect("expand_app_requirements() SHALL succeed");
        let reduced = reduce_app_reqs_via_cover(&reqs, &snap)
            .expect("reduce_app_reqs_via_cover() SHALL succeed");
        assert_eq!(
            reduced.len(),
            2,
            "min-cover SHALL use exactly 2 devices to cover the 4 responsive axes"
        );
    }

    // Underspec: ios:latest:2 with snapshot containing only 1 iOS major → error.
    #[test]
    fn expand_app_requirements_underspec_latest_errors() {
        let app = mk_app_with_devices("a", vec![dc(Some(vec!["ios:latest:2"]), None)]);
        let snap = vec![mk_device(
            "iPhone",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Phone,
            true,
        )];
        let result = expand_app_requirements(&app, &snap, None, CoverageStrategy::Min);
        assert!(
            result.is_err(),
            "ios:latest:2 with 1 version SHALL error under Min"
        );
        let msg = format!("{}", result.expect_err("operation SHALL fail"));
        assert!(
            msg.contains("requested 2"),
            "error SHALL mention requested count: {msg}"
        );
    }

    // Underspec under "one" strategy — no error, takes what's available.
    #[test]
    fn expand_app_requirements_underspec_one_strategy_tolerates() {
        let app = mk_app_with_devices("a", vec![dc(Some(vec!["ios:latest:2"]), None)]);
        let snap = vec![mk_device(
            "iPhone",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Phone,
            true,
        )];
        let result = expand_app_requirements(&app, &snap, None, CoverageStrategy::One);
        assert!(
            result.is_ok(),
            "One SHALL tolerate underspec: {:?}",
            result.err()
        );
    }

    // Empty devices block with booted iOS → one booted-platform box.
    #[test]
    fn expand_app_requirements_empty_devices_emits_booted_platform_boxes() {
        let app = mk_app_with_devices("a", vec![]);
        let snap = vec![mk_device(
            "iPhone",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Phone,
            true,
        )];
        let reqs = expand_app_requirements(&app, &snap, None, CoverageStrategy::Min)
            .expect("expand_app_requirements() SHALL succeed");
        assert_eq!(reqs.len(), 1, "one booted platform → one default box");
        assert_eq!(reqs[0].platform, Some(Platform::Ios));
        assert_eq!(
            reqs[0].booted,
            Some(true),
            "default empty-devices box SHALL require a booted device"
        );
    }

    // Empty devices block with both platforms booted → one box per.
    #[test]
    fn expand_app_requirements_empty_devices_both_platforms_booted() {
        let app = mk_app_with_devices("a", vec![]);
        let snap = vec![
            mk_device("iPhone", "u1", Platform::Ios, 26, DeviceType::Phone, true),
            mk_device(
                "Pixel",
                "u2",
                Platform::Android,
                34,
                DeviceType::Phone,
                true,
            ),
        ];
        let reqs = expand_app_requirements(&app, &snap, None, CoverageStrategy::Min)
            .expect("expand_app_requirements() SHALL succeed");
        assert_eq!(reqs.len(), 2, "both platforms booted → 2 default boxes");
        let platforms: std::collections::HashSet<_> =
            reqs.iter().filter_map(|r| r.platform).collect();
        assert!(platforms.contains(&Platform::Ios));
        assert!(platforms.contains(&Platform::Android));
    }

    // Empty devices block with nothing booted → error, no iOS default.
    #[test]
    fn expand_app_requirements_empty_devices_no_booted_errors() {
        let app = mk_app_with_devices("a", vec![]);
        let snap = vec![mk_device(
            "iPhone-offline",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Phone,
            /*booted=*/ false,
        )];
        let result = expand_app_requirements(&app, &snap, None, CoverageStrategy::Min);
        assert!(
            result.is_err(),
            "nothing booted SHALL error (no iOS bias fallback)"
        );
    }

    // Dedup: two redundant blocks emit the same box → deduped.
    #[test]
    fn expand_app_requirements_dedups_overlapping_blocks() {
        let app = mk_app_with_devices(
            "a",
            vec![
                dc(Some(vec!["ios:26"]), Some(vec!["phone"])),
                dc(Some(vec!["ios:26"]), Some(vec!["phone"])), // identical — dedup
            ],
        );
        let snap: Vec<DeviceInfo> = Vec::new();
        let reqs = expand_app_requirements(&app, &snap, None, CoverageStrategy::Min)
            .expect("expand_app_requirements() SHALL succeed");
        assert_eq!(
            reqs.len(),
            1,
            "identical blocks SHALL dedup to 1 requirement"
        );
    }

    // reduce_app_reqs_via_cover: one device covers both axes → 1 pinned requirement.
    #[test]
    fn reduce_app_reqs_via_cover_one_device_covers_all() {
        let reqs = vec![
            // Partial boxes: os + type
            AppRequirement {
                platform: Some(Platform::Ios),
                os_version: Some(OsVersionSpec::Exact {
                    platform: Platform::Ios,
                    major: 26,
                }),
                device_type: None,
                physical: None,
                name: None,
                playstore: None,
                accessibility_label: None,
                booted: None,
            },
            AppRequirement {
                platform: None,
                os_version: None,
                device_type: Some(DeviceType::Tablet),
                physical: None,
                name: None,
                playstore: None,
                accessibility_label: None,
                booted: None,
            },
        ];
        let snap = vec![mk_device(
            "iPad-26",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Tablet,
            true,
        )];
        let reduced = reduce_app_reqs_via_cover(&reqs, &snap)
            .expect("reduce_app_reqs_via_cover() SHALL succeed");
        assert_eq!(
            reduced.len(),
            1,
            "one device SHALL satisfy both partial boxes"
        );
        // Union: platform + os + type all present.
        assert_eq!(reduced[0].platform, Some(Platform::Ios));
        assert!(reduced[0].os_version.is_some());
        assert_eq!(reduced[0].device_type, Some(DeviceType::Tablet));
    }

    // Unrecognised `type` values error out (typo guard).
    #[test]
    fn expand_type_entries_rejects_unknown_values() {
        use golem_parser::{DeviceConstraint, StringOrVec};
        let dc = DeviceConstraint {
            os: None,
            device_type: Some(StringOrVec::Single("Tablet".into())), // wrong case
            name: None,
            accessibility_label: None,
            hardware: None,
            playstore: None,
            booted: None,
            expand: None,
        };
        let result = expand_type_entries(&dc);
        assert!(
            result.is_err(),
            "Unknown type SHALL error, not silently map to any-type"
        );
        let msg = format!("{}", result.expect_err("operation SHALL fail"));
        assert!(
            msg.contains("Tablet"),
            "error SHALL include the offending value: {msg}"
        );
    }

    // ── hardware axis expansion ─────────────────────────────────────

    fn dc_with_hardware(hw: Option<golem_parser::StringOrVec>) -> golem_parser::DeviceConstraint {
        golem_parser::DeviceConstraint {
            os: None,
            device_type: None,
            name: None,
            accessibility_label: None,
            hardware: hw,
            playstore: None,
            booted: None,
            expand: None,
        }
    }

    #[test]
    fn expand_hardware_entries_absent_accepts_either_shape() {
        let dc = dc_with_hardware(None);
        let result = expand_hardware_entries(&dc).expect("expand_hardware_entries() SHALL succeed");
        assert_eq!(
            result,
            vec![None],
            "omitting `hardware` SHALL accept either shape, as ONE box — \
             two pinned boxes would be a coverage axis demanding both"
        );
    }

    #[test]
    fn expand_hardware_entries_single_virtual_pins_false() {
        let dc = dc_with_hardware(Some(golem_parser::StringOrVec::Single("virtual".into())));
        let result = expand_hardware_entries(&dc).expect("expand_hardware_entries() SHALL succeed");
        assert_eq!(result, vec![Some(false)]);
    }

    #[test]
    fn expand_hardware_entries_single_real_pins_true() {
        let dc = dc_with_hardware(Some(golem_parser::StringOrVec::Single("real".into())));
        let result = expand_hardware_entries(&dc).expect("expand_hardware_entries() SHALL succeed");
        assert_eq!(result, vec![Some(true)]);
    }

    #[test]
    fn expand_hardware_entries_array_form_emits_two() {
        let dc = dc_with_hardware(Some(golem_parser::StringOrVec::Multiple(vec![
            "virtual".into(),
            "real".into(),
        ])));
        let result = expand_hardware_entries(&dc).expect("expand_hardware_entries() SHALL succeed");
        assert_eq!(
            result,
            vec![Some(false), Some(true)],
            "SHALL emit one entry per axis value, preserving order"
        );
    }

    #[test]
    fn expand_hardware_entries_rejects_empty_array() {
        let dc = dc_with_hardware(Some(golem_parser::StringOrVec::Multiple(vec![])));
        let result = expand_hardware_entries(&dc);
        assert!(
            result.is_err(),
            "SHALL reject `hardware = []` instead of silently emitting zero boxes"
        );
        let msg = format!("{}", result.expect_err("operation SHALL fail"));
        assert!(
            msg.contains("omit"),
            "error SHALL suggest omitting the field: {msg}"
        );
    }

    #[test]
    fn expand_hardware_entries_rejects_unknown_value() {
        let dc = dc_with_hardware(Some(golem_parser::StringOrVec::Single("sim".into())));
        let result = expand_hardware_entries(&dc);
        assert!(
            result.is_err(),
            "SHALL reject unknown values (e.g. \"sim\" instead of \"virtual\")"
        );
        let msg = format!("{}", result.expect_err("operation SHALL fail"));
        assert!(
            msg.contains("sim"),
            "error SHALL include offending value: {msg}"
        );
        assert!(
            msg.contains("virtual"),
            "error SHALL name allowed \"virtual\": {msg}"
        );
        assert!(
            msg.contains("real"),
            "error SHALL name allowed \"real\": {msg}"
        );
    }

    // JIT-one with multiple apps: SHALL produce one FlowRun carrying
    // one slot per app (or packed where compatible), not silently drop
    // apps after the first matching one.
    #[test]
    fn expand_one_multi_app_keeps_all_apps() {
        let app_a = mk_app_with_devices("a", vec![dc(Some(vec!["ios:latest"]), None)]);
        let app_b = mk_app_with_devices("b", vec![dc(Some(vec!["android:latest"]), None)]);
        let snap = vec![
            mk_device("iPhone", "u1", Platform::Ios, 26, DeviceType::Phone, true),
            mk_device(
                "Pixel",
                "u2",
                Platform::Android,
                34,
                DeviceType::Phone,
                true,
            ),
        ];
        let a_reqs = expand_app_requirements(&app_a, &snap, None, CoverageStrategy::One)
            .expect("expand_app_requirements() SHALL succeed");
        let b_reqs = expand_app_requirements(&app_b, &snap, None, CoverageStrategy::One)
            .expect("expand_app_requirements() SHALL succeed");
        let mut groups: Vec<CoverageGroup> = Vec::new();
        let runs = expand_jit(
            0,
            &[("a".to_string(), a_reqs), ("b".to_string(), b_reqs)],
            &snap,
            &mut groups,
            CoverageStrategy::One,
            Some(1),
        )
        .expect("value SHALL be present");
        assert_eq!(runs.len(), 1, "one SHALL emit a single FlowRun");
        let slots = &runs[0].slots;
        assert_eq!(
            slots.len(),
            2,
            "multi-app flow SHALL produce one slot per incompatible platform"
        );
        let apps: std::collections::HashSet<_> =
            slots.iter().flat_map(|s| s.apps.iter().cloned()).collect();
        assert!(apps.contains("a"), "app a SHALL be present");
        assert!(
            apps.contains("b"),
            "app b SHALL be present — not silently dropped"
        );
        assert_eq!(groups.len(), 1, "JIT-one SHALL register one coverage group");
        assert_eq!(groups[0].max_runs, Some(1));
        assert_eq!(groups[0].strategy, CoverageStrategy::One);
        assert_eq!(runs[0].coverage_group, Some(0));
        assert_eq!(
            runs[0].covers_boxes.len(),
            2,
            "one FlowRun SHALL cover one pool entry per app"
        );
    }

    // JIT-one with coverage fan-out: multi-version os SHALL produce
    // N FlowRuns (one per reachable version), all sharing one group.
    #[test]
    fn expand_one_os_fanout_produces_n_flowruns_sharing_group() {
        let app = mk_app_with_devices("a", vec![dc(Some(vec!["ios:18", "ios:26"]), None)]);
        let snap = vec![
            mk_device(
                "iPhone-18",
                "u1",
                Platform::Ios,
                18,
                DeviceType::Phone,
                true,
            ),
            mk_device(
                "iPhone-26",
                "u2",
                Platform::Ios,
                26,
                DeviceType::Phone,
                true,
            ),
        ];
        let reqs = expand_app_requirements(&app, &snap, None, CoverageStrategy::One)
            .expect("expand_app_requirements() SHALL succeed");
        let mut groups: Vec<CoverageGroup> = Vec::new();
        let runs = expand_jit(
            0,
            &[("a".to_string(), reqs)],
            &snap,
            &mut groups,
            CoverageStrategy::One,
            Some(1),
        )
        .expect("value SHALL be present");
        assert_eq!(runs.len(), 2, "SHALL emit one FlowRun per os fan-out");
        assert!(
            runs.iter().all(|r| r.coverage_group == Some(0)),
            "SHALL share the same group"
        );
        assert_eq!(
            groups[0].boxes.len(),
            2,
            "pool SHALL hold both reachable boxes"
        );
    }

    // Smart strategy: same fan-out but max_runs=None → stop-on-all-ticked.
    #[test]
    fn expand_smart_strategy_uses_none_max_runs() {
        let app = mk_app_with_devices("a", vec![dc(Some(vec!["ios:18", "ios:26"]), None)]);
        let snap = vec![
            mk_device(
                "iPhone-18",
                "u1",
                Platform::Ios,
                18,
                DeviceType::Phone,
                true,
            ),
            mk_device(
                "iPhone-26",
                "u2",
                Platform::Ios,
                26,
                DeviceType::Phone,
                true,
            ),
        ];
        let reqs = expand_app_requirements(&app, &snap, None, CoverageStrategy::Smart)
            .expect("expand_app_requirements() SHALL succeed");
        let mut groups: Vec<CoverageGroup> = Vec::new();
        let runs = expand_jit(
            0,
            &[("a".to_string(), reqs)],
            &snap,
            &mut groups,
            CoverageStrategy::Smart,
            None,
        )
        .expect("value SHALL be present");
        assert_eq!(
            groups[0].max_runs, None,
            "Smart SHALL have no run-count cap — stop on pool fully ticked"
        );
        assert_eq!(groups[0].strategy, CoverageStrategy::Smart);
        assert_eq!(runs.len(), 2);
    }

    // JIT with all boxes unreachable in snapshot → error.
    #[test]
    fn expand_jit_errors_when_no_box_reachable() {
        let app = mk_app_with_devices("a", vec![dc(Some(vec!["android:34"]), None)]);
        let reqs = vec![AppRequirement {
            platform: Some(Platform::Android),
            os_version: Some(OsVersionSpec::Exact {
                platform: Platform::Android,
                major: 34,
            }),
            device_type: None,
            physical: None,
            name: None,
            playstore: None,
            accessibility_label: None,
            booted: None,
        }];
        let snap = vec![mk_device(
            "iPhone",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Phone,
            true,
        )];
        let mut groups: Vec<CoverageGroup> = Vec::new();
        let result = expand_jit(
            0,
            &[("a".to_string(), reqs)],
            &snap,
            &mut groups,
            CoverageStrategy::One,
            Some(1),
        );
        let _ = app;
        assert!(result.is_err(), "no reachable box SHALL error");
    }

    // ── shape_label / describe_slot rendering ───────────────────────

    fn empty_slot() -> DeviceSlot {
        DeviceSlot {
            platform: None,
            os_version: None,
            device_type: None,
            physical: None,
            name: None,
            playstore: None,
            accessibility_label: None,
            booted: None,
            apps: Vec::new(),
        }
    }

    // 1. A fully-unset slot renders as the platform-agnostic marker only.
    #[test]
    fn shape_label_all_none_is_any_platform() {
        let slot = empty_slot();
        assert_eq!(
            shape_label(&slot),
            "any-platform",
            "all-None slot SHALL render as just the any-platform marker"
        );
    }

    // 2. Exact os version renders bare major; Minimum appends `+`.
    #[test]
    fn shape_label_exact_and_minimum_versions() {
        let mut exact = empty_slot();
        exact.platform = Some(Platform::Ios);
        exact.os_version = Some(OsVersionSpec::Exact {
            platform: Platform::Ios,
            major: 18,
        });
        assert_eq!(
            shape_label(&exact),
            "ios/v18",
            "Exact version SHALL render as v<major>"
        );

        let mut min = empty_slot();
        min.platform = Some(Platform::Android);
        min.os_version = Some(OsVersionSpec::Minimum {
            platform: Platform::Android,
            major: 34,
        });
        assert_eq!(
            shape_label(&min),
            "android/v34+",
            "Minimum version SHALL render as v<major>+"
        );
    }

    // 3. Latest renders `latest` for count<=1 and `latest:N` for count>1.
    #[test]
    fn shape_label_latest_count_variants() {
        let mut one = empty_slot();
        one.platform = Some(Platform::Ios);
        one.os_version = Some(OsVersionSpec::Latest {
            platform: Platform::Ios,
            count: 1,
        });
        assert_eq!(
            shape_label(&one),
            "ios/latest",
            "Latest count=1 SHALL render as bare `latest`"
        );

        let mut two = empty_slot();
        two.platform = Some(Platform::Ios);
        two.os_version = Some(OsVersionSpec::Latest {
            platform: Platform::Ios,
            count: 2,
        });
        assert_eq!(
            shape_label(&two),
            "ios/latest:2",
            "Latest count>1 SHALL render as `latest:<count>`"
        );
    }

    // 4. type, physical=false (sim), name, and booted=true segments all
    //    render in order; physical=true renders `physical`.
    #[test]
    fn shape_label_full_segment_order() {
        let mut slot = empty_slot();
        slot.platform = Some(Platform::Ios);
        slot.os_version = Some(OsVersionSpec::Exact {
            platform: Platform::Ios,
            major: 26,
        });
        slot.device_type = Some(DeviceType::Tablet);
        slot.physical = Some(false);
        slot.name = Some("iPad".into());
        slot.booted = Some(true);
        assert_eq!(
            shape_label(&slot),
            "ios/v26/tablet/sim/name=iPad/booted",
            "segments SHALL render platform/version/type/physical/name/booted in order"
        );

        let mut phys = empty_slot();
        phys.platform = Some(Platform::Android);
        phys.physical = Some(true);
        assert_eq!(
            shape_label(&phys),
            "android/physical",
            "physical=true SHALL render as `physical`"
        );
    }

    // 5. booted=Some(false) is NOT rendered (only Some(true) shows).
    #[test]
    fn shape_label_booted_false_omitted() {
        let mut slot = empty_slot();
        slot.platform = Some(Platform::Ios);
        slot.booted = Some(false);
        assert_eq!(
            shape_label(&slot),
            "ios",
            "booted=Some(false) SHALL NOT add a `booted` segment"
        );
    }

    // 6. describe_slot appends an apps suffix; empty apps reads `no apps`.
    #[test]
    fn describe_slot_apps_suffix() {
        let mut slot = empty_slot();
        slot.platform = Some(Platform::Ios);
        assert_eq!(
            describe_slot(&slot),
            "ios no apps",
            "empty apps SHALL render `no apps`"
        );

        slot.apps = vec!["a".into(), "b".into()];
        assert_eq!(
            describe_slot(&slot),
            "ios apps=[a,b]",
            "apps SHALL render comma-joined inside apps=[...]"
        );
    }

    // ── device_matches_slot per-axis ────────────────────────────────

    // 7. A slot with all-None fields matches any device.
    #[test]
    fn device_matches_slot_all_none_matches_anything() {
        let d = mk_device("iPhone", "u1", Platform::Ios, 26, DeviceType::Phone, true);
        assert!(
            device_matches_slot(&d, &empty_slot()),
            "all-None slot SHALL match every device"
        );
    }

    // 8. Platform mismatch rejects.
    #[test]
    fn device_matches_slot_platform_mismatch() {
        let d = mk_device("iPhone", "u1", Platform::Ios, 26, DeviceType::Phone, true);
        let mut slot = empty_slot();
        slot.platform = Some(Platform::Android);
        assert!(
            !device_matches_slot(&d, &slot),
            "platform mismatch SHALL reject"
        );
    }

    // 9. Exact version requires equality; Minimum requires >=.
    #[test]
    fn device_matches_slot_version_exact_and_minimum() {
        let d = mk_device("iPhone", "u1", Platform::Ios, 18, DeviceType::Phone, true);

        let mut exact_ok = empty_slot();
        exact_ok.os_version = Some(OsVersionSpec::Exact {
            platform: Platform::Ios,
            major: 18,
        });
        assert!(
            device_matches_slot(&d, &exact_ok),
            "Exact equal major SHALL match"
        );

        let mut exact_no = empty_slot();
        exact_no.os_version = Some(OsVersionSpec::Exact {
            platform: Platform::Ios,
            major: 26,
        });
        assert!(
            !device_matches_slot(&d, &exact_no),
            "Exact unequal major SHALL reject"
        );

        let mut min_ok = empty_slot();
        min_ok.os_version = Some(OsVersionSpec::Minimum {
            platform: Platform::Ios,
            major: 16,
        });
        assert!(
            device_matches_slot(&d, &min_ok),
            "Minimum below device major SHALL match"
        );

        let mut min_no = empty_slot();
        min_no.os_version = Some(OsVersionSpec::Minimum {
            platform: Platform::Ios,
            major: 26,
        });
        assert!(
            !device_matches_slot(&d, &min_no),
            "Minimum above device major SHALL reject"
        );
    }

    // 10. Latest version spec is permissive — matches any major.
    #[test]
    fn device_matches_slot_latest_is_permissive() {
        let d = mk_device("iPhone", "u1", Platform::Ios, 18, DeviceType::Phone, true);
        let mut slot = empty_slot();
        slot.os_version = Some(OsVersionSpec::Latest {
            platform: Platform::Ios,
            count: 1,
        });
        assert!(
            device_matches_slot(&d, &slot),
            "Latest SHALL match any major (resolution happens upstream)"
        );
    }

    // 11. device_type, name, and booted axes each reject on mismatch.
    #[test]
    fn device_matches_slot_type_name_booted_axes() {
        let d = mk_device("iPhone", "u1", Platform::Ios, 26, DeviceType::Phone, true);

        let mut wrong_type = empty_slot();
        wrong_type.device_type = Some(DeviceType::Tablet);
        assert!(
            !device_matches_slot(&d, &wrong_type),
            "device_type mismatch SHALL reject"
        );

        let mut wrong_name = empty_slot();
        wrong_name.name = Some("iPad".into());
        assert!(
            !device_matches_slot(&d, &wrong_name),
            "name mismatch SHALL reject"
        );

        let mut want_shutdown = empty_slot();
        want_shutdown.booted = Some(false);
        assert!(
            !device_matches_slot(&d, &want_shutdown),
            "booted device against booted=Some(false) SHALL reject"
        );

        let mut want_booted = empty_slot();
        want_booted.booted = Some(true);
        assert!(
            device_matches_slot(&d, &want_booted),
            "booted device against booted=Some(true) SHALL match"
        );
    }

    // 12. playstore / accessibility_label on a slot are not on DeviceInfo,
    //     so they NEVER reject — any device passes.
    #[test]
    fn device_matches_slot_ignores_playstore_and_a11y() {
        let d = mk_device("iPhone", "u1", Platform::Ios, 26, DeviceType::Phone, true);
        let mut slot = empty_slot();
        slot.playstore = Some(true);
        slot.accessibility_label = Some("label".into());
        assert!(
            device_matches_slot(&d, &slot),
            "playstore/accessibility_label SHALL not gate plan-time matching"
        );
    }

    // ── compute_device_availability ─────────────────────────────────

    // 13. Each unique slot shape yields one line with booted/shutdown/
    //     physical counts; identical shapes are deduped to one line.
    #[test]
    fn compute_device_availability_counts_and_dedups() {
        let mut slot = empty_slot();
        slot.platform = Some(Platform::Ios);
        let runs = vec![
            FlowRun {
                flow_idx: 0,
                slots: vec![slot.clone()],
                coverage_group: None,
                covers_boxes: Vec::new(),
                repeat_index: 0,
            },
            // Second run with identical slot shape — must dedup to one line.
            FlowRun {
                flow_idx: 0,
                slots: vec![slot.clone()],
                coverage_group: None,
                covers_boxes: Vec::new(),
                repeat_index: 0,
            },
        ];
        let mut shutdown_ios = mk_device(
            "iPhone-off",
            "u2",
            Platform::Ios,
            18,
            DeviceType::Phone,
            false,
        );
        shutdown_ios.state = DeviceState::Shutdown;
        let snap = vec![
            mk_device("iPhone", "u1", Platform::Ios, 26, DeviceType::Phone, true),
            shutdown_ios,
            // Android device must NOT match an ios slot.
            mk_device(
                "Pixel",
                "u3",
                Platform::Android,
                34,
                DeviceType::Phone,
                true,
            ),
        ];
        let lines = compute_device_availability(&runs, &snap);
        assert_eq!(
            lines.len(),
            1,
            "identical slot shapes SHALL dedup to one line"
        );
        let line = &lines[0];
        assert!(
            line.contains("ios"),
            "line SHALL be labelled for the ios shape: {line}"
        );
        assert!(
            line.contains("2 device(s)"),
            "SHALL count 2 matching ios devices: {line}"
        );
        assert!(line.contains("1 booted"), "SHALL report 1 booted: {line}");
        assert!(
            line.contains("1 shutdown"),
            "SHALL report 1 shutdown: {line}"
        );
    }

    // 14. physical segment only appears when at least one physical device
    //     matches; absent otherwise.
    #[test]
    fn compute_device_availability_omits_physical_when_none() {
        let mut slot = empty_slot();
        slot.platform = Some(Platform::Ios);
        let runs = vec![FlowRun {
            flow_idx: 0,
            slots: vec![slot],
            coverage_group: None,
            covers_boxes: Vec::new(),
            repeat_index: 0,
        }];
        let snap = vec![mk_device(
            "iPhone",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Phone,
            true,
        )];
        let lines = compute_device_availability(&runs, &snap);
        assert_eq!(lines.len(), 1);
        assert!(
            !lines[0].contains("physical"),
            "no physical match SHALL omit the physical segment: {}",
            lines[0]
        );
    }

    // ── merge_project_apps ──────────────────────────────────────────

    fn flow_with_app(app: AppConfig) -> FlowFile {
        let mut flow = parse_flow("[flow]\nname = \"f\"\n").expect("base flow SHALL parse");
        flow.flow.apps = vec![app];
        flow
    }

    // 15. Flow values always win — a flow that already set bundle keeps it
    //     even when the project entry differs.
    #[test]
    fn merge_project_apps_fills_and_yields_a_bundle_table() {
        let table = golem_parser::BundleId::PerPlatform {
            ios: Some("com.example.app".into()),
            android: Some("com.example.app.android".into()),
        };
        let mut proj = project_app("a", "unused", None);
        proj.bundle = Some(table.clone());

        let mut bare = mk_app_with_devices("a", vec![]);
        bare.bundle = None;
        let mut flow = flow_with_app(bare);
        merge_project_apps(&mut flow, std::slice::from_ref(&proj));
        assert_eq!(
            flow.flow.apps[0].bundle,
            Some(table),
            "a flow app with no bundle SHALL take the project's table"
        );

        let mut own = mk_app_with_devices("a", vec![]);
        own.bundle = Some("com.example.flow".into());
        let mut flow = flow_with_app(own);
        merge_project_apps(&mut flow, &[proj]);
        assert_eq!(
            flow.flow.apps[0].bundle,
            Some("com.example.flow".into()),
            "a flow's own bundle string SHALL win over the project's table"
        );
    }

    #[test]
    fn merge_project_apps_flow_value_wins() {
        let mut app = mk_app_with_devices("a", vec![]);
        app.bundle = Some("com.example.flow.win".into());
        let mut flow = flow_with_app(app);
        let projects = vec![project_app(
            "a",
            "com.example.project.lose",
            Some("scripts/p.sh"),
        )];
        merge_project_apps(&mut flow, &projects);
        assert_eq!(
            flow.flow.apps[0].bundle,
            Some("com.example.flow.win".into()),
            "flow-set bundle SHALL win over project bundle"
        );
        // install_script was None on the flow → filled from project.
        assert!(
            flow.flow.apps[0].install_script.is_some(),
            "absent flow install_script SHALL be filled from project"
        );
    }

    // 16. install_timeout_ms and devices gaps are filled from the project
    //     entry when the flow leaves them empty.
    #[test]
    fn merge_project_apps_fills_timeout_and_devices() {
        let mut app = mk_app_with_devices("a", vec![]);
        app.bundle = None;
        app.install_timeout_ms = None;
        let mut flow = flow_with_app(app);
        let mut proj = project_app("a", "com.a", None);
        proj.install_timeout_ms = Some(9000);
        proj.devices = vec![dc(Some(vec!["ios"]), None)];
        merge_project_apps(&mut flow, &[proj]);
        assert_eq!(
            flow.flow.apps[0].install_timeout_ms,
            Some(9000),
            "absent flow install_timeout_ms SHALL be filled from project"
        );
        assert_eq!(
            flow.flow.apps[0].devices.len(),
            1,
            "empty flow devices SHALL be filled from project devices"
        );
    }

    // 16b. Absent flow install_env is gap-filled from the project entry;
    // a flow that sets its own wins wholesale.
    #[test]
    fn merge_project_apps_fills_and_respects_install_env() {
        use std::collections::HashMap;
        let proj_env: HashMap<String, String> = [("APP_ENV".to_string(), "staging".to_string())]
            .into_iter()
            .collect();

        // Gap-fill: flow has no install_env → inherits project's.
        let mut app = mk_app_with_devices("a", vec![]);
        app.install_env = None;
        let mut flow = flow_with_app(app);
        let mut proj = project_app("a", "com.a", None);
        proj.install_env = Some(proj_env.clone());
        merge_project_apps(&mut flow, &[proj]);
        assert_eq!(
            flow.flow.apps[0].install_env,
            Some(proj_env),
            "absent flow install_env SHALL be filled from project"
        );

        // Flow wins: a flow-set install_env is not overwritten.
        let flow_env: HashMap<String, String> = [("APP_ENV".to_string(), "prod".to_string())]
            .into_iter()
            .collect();
        let mut app2 = mk_app_with_devices("a", vec![]);
        app2.install_env = Some(flow_env.clone());
        let mut flow2 = flow_with_app(app2);
        let mut proj2 = project_app("a", "com.a", None);
        proj2.install_env = Some(
            [("APP_ENV".to_string(), "staging".to_string())]
                .into_iter()
                .collect(),
        );
        merge_project_apps(&mut flow2, &[proj2]);
        assert_eq!(
            flow2.flow.apps[0].install_env,
            Some(flow_env),
            "a flow-set install_env SHALL win over the project entry"
        );
    }

    // 17. An app with no matching project entry is left untouched.
    #[test]
    fn merge_project_apps_no_matching_name_no_change() {
        let app = mk_app_with_devices("orphan", vec![]);
        let mut flow = flow_with_app(app);
        let before = flow.flow.apps[0].bundle.clone();
        merge_project_apps(&mut flow, &[project_app("other", "com.other", None)]);
        assert_eq!(
            flow.flow.apps[0].bundle, before,
            "an app with no project match SHALL be unchanged"
        );
    }

    // ── resolve_app_profiles (A2) ────────────────────────────────────

    fn app_p(name: &str, bundle: Option<&str>, profile: Option<&str>) -> AppConfig {
        AppConfig {
            name: name.into(),
            bundle: bundle.map(Into::into),
            devices: Vec::new(),
            install_script: None,
            install_timeout_ms: None,
            install_env: None,
            profile: profile.map(Into::into),
            permissions: Default::default(),
        }
    }

    fn papp_p(
        name: &str,
        bundle: &str,
        script: Option<&str>,
        profile: Option<&str>,
    ) -> ProjectAppConfig {
        let mut p = project_app(name, bundle, script);
        p.profile = profile.map(Into::into);
        p
    }

    fn flow_with_apps(apps: Vec<AppConfig>) -> FlowFile {
        let mut flow = parse_flow("[flow]\nname = \"f\"\n").expect("base flow SHALL parse");
        flow.flow.apps = apps;
        flow
    }

    // Bare run selects the catch-all; a profiled entry is ignored.
    #[test]
    fn resolve_no_profile_uses_catch_all() {
        let mut flow = flow_with_apps(vec![app_p("app", None, None)]);
        let proj = vec![
            papp_p("app", "com.default", Some("s.sh"), None),
            papp_p("app", "com.eas", Some("e.sh"), Some("eas")),
        ];
        let notes = resolve_app_profiles(&mut flow, &proj, None).expect("SHALL resolve");
        assert_eq!(flow.flow.apps.len(), 1);
        assert_eq!(flow.flow.apps[0].bundle, Some("com.default".into()));
        assert!(notes.is_empty(), "bare run SHALL be quiet");
    }

    // --profile selects the matching entry; catch-all is not merged in.
    #[test]
    fn resolve_profile_selects_entry_no_cross_bleed() {
        let mut flow = flow_with_apps(vec![app_p("app", None, None)]);
        let proj = vec![
            papp_p("app", "com.default", Some("s.sh"), None),
            papp_p("app", "com.eas", Some("e.sh"), Some("eas")),
        ];
        let notes = resolve_app_profiles(&mut flow, &proj, Some("eas")).expect("SHALL resolve");
        assert_eq!(flow.flow.apps[0].bundle, Some("com.eas".into()));
        assert!(
            matches!(&flow.flow.apps[0].install_script,
                Some(golem_parser::InstallScriptValue::Single(s)) if s == "e.sh"),
            "profile entry's own install_script SHALL win, not the catch-all's"
        );
        assert!(notes.is_empty(), "a matched profile SHALL not warn");
    }

    // Per-key merge: a flow entry field-merges over the project entry of the
    // SAME (name, profile) key; flow wins, project fills gaps.
    #[test]
    fn resolve_merges_within_key_flow_wins() {
        let mut flow = flow_with_apps(vec![app_p("app", Some("com.flow"), Some("eas"))]);
        let proj = vec![papp_p("app", "com.proj", Some("e.sh"), Some("eas"))];
        resolve_app_profiles(&mut flow, &proj, Some("eas")).expect("SHALL resolve");
        assert_eq!(
            flow.flow.apps[0].bundle,
            Some("com.flow".into()),
            "flow bundle SHALL win"
        );
        assert!(
            flow.flow.apps[0].install_script.is_some(),
            "absent flow install_script SHALL be filled from the same-key project entry"
        );
    }

    // Unknown profile falls back to the catch-all — by design, an info note.
    #[test]
    fn resolve_unknown_profile_falls_back_with_info() {
        let mut flow = flow_with_apps(vec![app_p("app", None, None)]);
        let proj = vec![papp_p("app", "com.default", Some("s.sh"), None)];
        let notes = resolve_app_profiles(&mut flow, &proj, Some("ci")).expect("SHALL resolve");
        assert_eq!(flow.flow.apps[0].bundle, Some("com.default".into()));
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("info:") && n.contains("ci")),
            "fallback SHALL emit an info note, got: {notes:?}"
        );
        assert!(
            notes.iter().any(|n| n.contains("typo")),
            "a profile matching nothing SHALL note a likely typo"
        );
    }

    // Mixed flow: one profile-varying app + one always-fixed app.
    #[test]
    fn resolve_mixed_flow() {
        let mut flow = flow_with_apps(vec![
            app_p("varies", None, None),
            app_p("fixed", None, None),
        ]);
        let proj = vec![
            papp_p("varies", "com.example.varies.default", None, None),
            papp_p("varies", "com.example.varies.eas", None, Some("eas")),
            papp_p("fixed", "com.fixed", None, None),
        ];
        resolve_app_profiles(&mut flow, &proj, Some("eas")).expect("SHALL resolve");
        let varies = flow
            .flow
            .apps
            .iter()
            .find(|a| a.name == "varies")
            .expect("varies SHALL resolve");
        let fixed = flow
            .flow
            .apps
            .iter()
            .find(|a| a.name == "fixed")
            .expect("fixed SHALL resolve");
        assert_eq!(varies.bundle, Some("com.example.varies.eas".into()));
        assert_eq!(fixed.bundle, Some("com.fixed".into()));
    }

    fn os_of(app: &AppConfig) -> Vec<String> {
        app.devices
            .iter()
            .filter_map(|d| d.os.as_ref())
            .flat_map(|os| os.to_vec())
            .collect()
    }

    fn with_devices(mut app: AppConfig, os: &str) -> AppConfig {
        app.devices = vec![dc(Some(vec![os]), None)];
        app
    }

    fn with_permission(mut app: AppConfig, name: &str) -> AppConfig {
        app.permissions.insert(name.into(), "allow".into());
        app
    }

    fn proj_with_devices(mut app: ProjectAppConfig, os: &str) -> ProjectAppConfig {
        app.devices = vec![dc(Some(vec![os]), None)];
        app
    }

    #[test]
    fn a_project_profile_entry_keeps_the_flows_devices_and_permissions() {
        let mut flow = flow_with_apps(vec![with_permission(
            with_devices(app_p("app", None, None), "ios:latest"),
            "location",
        )]);
        let proj = vec![
            papp_p("app", "com.example.app", Some("s.sh"), None),
            papp_p("app", "com.example.app", Some("dev.sh"), Some("dev")),
        ];
        resolve_app_profiles(&mut flow, &proj, Some("dev")).expect("SHALL resolve");
        let app = &flow.flow.apps[0];
        assert!(
            matches!(&app.install_script,
                Some(golem_parser::InstallScriptValue::Single(s)) if s == "dev.sh"),
            "the profile entry's build fields SHALL win"
        );
        assert_eq!(os_of(app), vec!["ios:latest"]);
        assert_eq!(
            app.permissions.get("location").map(String::as_str),
            Some("allow")
        );
    }

    #[test]
    fn the_flows_default_devices_come_before_the_projects_profile_devices() {
        let mut flow = flow_with_apps(vec![with_devices(app_p("app", None, None), "ios:17")]);
        let proj = vec![proj_with_devices(
            papp_p("app", "com.example.app", None, Some("dev")),
            "android:latest",
        )];
        resolve_app_profiles(&mut flow, &proj, Some("dev")).expect("SHALL resolve");
        assert_eq!(os_of(&flow.flow.apps[0]), vec!["ios:17"]);
    }

    #[test]
    fn a_flow_profile_entrys_own_devices_and_permissions_win() {
        let mut flow = flow_with_apps(vec![
            with_permission(with_devices(app_p("app", None, None), "ios:17"), "camera"),
            with_permission(
                with_devices(app_p("app", Some("com.example.app"), Some("dev")), "ios:18"),
                "photos",
            ),
        ]);
        resolve_app_profiles(&mut flow, &[], Some("dev")).expect("SHALL resolve");
        let app = &flow.flow.apps[0];
        assert_eq!(os_of(app), vec!["ios:18"]);
        assert!(app.permissions.contains_key("photos"));
        assert!(!app.permissions.contains_key("camera"));
    }

    #[test]
    fn a_profile_entry_without_devices_takes_the_project_defaults() {
        let mut flow = flow_with_apps(vec![app_p("app", None, None)]);
        let proj = vec![
            proj_with_devices(papp_p("app", "com.example.app", None, None), "ios:latest"),
            papp_p("app", "com.example.app", None, Some("dev")),
        ];
        resolve_app_profiles(&mut flow, &proj, Some("dev")).expect("SHALL resolve");
        assert_eq!(os_of(&flow.flow.apps[0]), vec!["ios:latest"]);
    }

    #[test]
    fn the_default_entrys_bundle_does_not_carry_to_a_profile() {
        let mut flow = flow_with_apps(vec![app_p("app", Some("com.example.app"), None)]);
        let proj = vec![papp_p("app", "com.example.dev", None, Some("dev"))];
        resolve_app_profiles(&mut flow, &proj, Some("dev")).expect("SHALL resolve");
        assert_eq!(flow.flow.apps[0].bundle, Some("com.example.dev".into()));
    }

    #[test]
    fn a_session_pick_takes_devices_from_the_default_entry() {
        let proj = vec![
            proj_with_devices(papp_p("app", "com.example.app", None, None), "ios:latest"),
            papp_p("app", "com.example.dev", None, Some("dev")),
        ];
        let picked = pick_project_apps(&proj, Some("dev"), Some("app")).expect("SHALL pick");
        assert_eq!(picked[0].bundle, Some("com.example.dev".into()));
        let os: Vec<String> = picked[0]
            .devices
            .iter()
            .filter_map(|d| d.os.as_ref())
            .flat_map(|os| os.to_vec())
            .collect();
        assert_eq!(os, vec!["ios:latest"]);
    }

    // A duplicate (name, profile) in one source is ambiguous → error.
    #[test]
    fn resolve_duplicate_key_errors() {
        let mut flow = flow_with_apps(vec![app_p("app", None, None)]);
        let proj = vec![
            papp_p("app", "com.a", None, Some("eas")),
            papp_p("app", "com.b", None, Some("eas")),
        ];
        let err = resolve_app_profiles(&mut flow, &proj, Some("eas"))
            .expect_err("duplicate (name, profile) SHALL error");
        assert!(format!("{err}").contains("duplicate"));
    }

    // No (name, P) entry AND no catch-all → hard error naming the app.
    // The flow entry is profile-tagged (not a catch-all), and no profile-less
    // entry exists anywhere, so there is nothing to fall back to.
    #[test]
    fn resolve_no_catch_all_hard_errors() {
        let mut flow = flow_with_apps(vec![app_p("app", None, Some("eas"))]);
        let proj = vec![papp_p("app", "com.eas", None, Some("eas"))];
        let err = resolve_app_profiles(&mut flow, &proj, Some("ci"))
            .expect_err("no matching profile and no catch-all SHALL hard error");
        let msg = format!("{err}");
        assert!(msg.contains("app") && msg.contains("ci"), "got: {msg}");
    }

    // Bare run against an app that only has profile-scoped entries → error
    // pointing at --profile.
    #[test]
    fn resolve_bare_run_requires_catch_all() {
        let mut flow = flow_with_apps(vec![app_p("app", None, Some("eas"))]);
        let proj = vec![papp_p("app", "com.eas", None, Some("eas"))];
        let err = resolve_app_profiles(&mut flow, &proj, None)
            .expect_err("bare run with only profiled entries SHALL error");
        assert!(format!("{err}").contains("--profile"));
    }

    // ── union_requirements / slot_compatible_with ───────────────────

    // 18. union takes the first Some(_) per axis across the inputs.
    #[test]
    fn union_requirements_takes_first_some_per_axis() {
        let a = AppRequirement {
            platform: None,
            os_version: Some(OsVersionSpec::Exact {
                platform: Platform::Ios,
                major: 26,
            }),
            device_type: None,
            physical: None,
            name: None,
            playstore: None,
            accessibility_label: None,
            booted: None,
        };
        let b = AppRequirement {
            platform: Some(Platform::Ios),
            os_version: Some(OsVersionSpec::Exact {
                platform: Platform::Ios,
                major: 18,
            }),
            device_type: Some(DeviceType::Tablet),
            physical: Some(true),
            name: None,
            playstore: None,
            accessibility_label: None,
            booted: None,
        };
        let u = union_requirements(&[&a, &b]);
        // platform: a is None → take b's Some.
        assert_eq!(
            u.platform,
            Some(Platform::Ios),
            "platform SHALL take first Some (b)"
        );
        // os_version: a's Some wins (first in iteration order).
        assert!(
            matches!(u.os_version, Some(OsVersionSpec::Exact { major: 26, .. })),
            "os_version SHALL keep the first Some (a's major 26)"
        );
        assert_eq!(
            u.device_type,
            Some(DeviceType::Tablet),
            "device_type SHALL take b's Some"
        );
        assert_eq!(u.physical, Some(true));
    }

    // 19. slot_compatible_with requires exact equality on every axis —
    //     a single differing field rejects packing.
    #[test]
    fn slot_compatible_with_requires_exact_match() {
        let mut slot = empty_slot();
        slot.platform = Some(Platform::Ios);
        slot.device_type = Some(DeviceType::Phone);
        let req_match = AppRequirement {
            platform: Some(Platform::Ios),
            os_version: None,
            device_type: Some(DeviceType::Phone),
            physical: None,
            name: None,
            playstore: None,
            accessibility_label: None,
            booted: None,
        };
        assert!(
            slot_compatible_with(&slot, &req_match),
            "identical axes SHALL be compatible"
        );
        let mut req_diff = req_match.clone();
        req_diff.device_type = Some(DeviceType::Tablet);
        assert!(
            !slot_compatible_with(&slot, &req_diff),
            "a single differing axis SHALL block packing"
        );
    }

    // ── cover_and_union short-circuits ──────────────────────────────

    // 20. Empty reqs → empty output, no uncovered claim.
    #[test]
    fn cover_and_union_empty_reqs_short_circuits() {
        let snap = vec![mk_device(
            "iPhone",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Phone,
            true,
        )];
        let (reduced, uncovered) = cover_and_union(&[], &snap);
        assert!(reduced.is_empty(), "empty reqs SHALL yield no reduced reqs");
        assert!(
            uncovered.is_empty(),
            "empty reqs SHALL claim nothing uncovered"
        );
    }

    // 21. Empty snapshot → reqs passed through unchanged, nothing uncovered
    //     (scheduler resolves at execute time).
    #[test]
    fn cover_and_union_empty_snapshot_passes_reqs_through() {
        let reqs = vec![AppRequirement {
            platform: Some(Platform::Ios),
            os_version: Some(OsVersionSpec::Latest {
                platform: Platform::Ios,
                count: 1,
            }),
            device_type: None,
            physical: None,
            name: None,
            playstore: None,
            accessibility_label: None,
            booted: None,
        }];
        let (reduced, uncovered) = cover_and_union(&reqs, &[]);
        assert_eq!(
            reduced.len(),
            1,
            "empty snapshot SHALL pass reqs through unchanged"
        );
        assert!(
            uncovered.is_empty(),
            "empty snapshot SHALL NOT claim uncovered boxes"
        );
    }

    // ── expand_os_pairs ─────────────────────────────────────────────

    // 22. No `os` field, no override → one pair per platform (any version).
    #[test]
    fn expand_os_pairs_no_os_defaults_to_both_platforms() {
        let d = dc(None, None);
        let pairs =
            expand_os_pairs(&d, &[], None, CoverageStrategy::Min).expect("no-os SHALL succeed");
        assert_eq!(
            pairs.len(),
            2,
            "no-os no-override SHALL emit a pair per platform"
        );
        let plats: std::collections::HashSet<_> = pairs.iter().map(|(p, _)| *p).collect();
        assert!(plats.contains(&Platform::Ios) && plats.contains(&Platform::Android));
        assert!(
            pairs.iter().all(|(_, v)| v.is_none()),
            "default SHALL pin no version"
        );
    }

    // 23. No `os` field WITH platform override → single pair on that platform.
    #[test]
    fn expand_os_pairs_no_os_with_override() {
        let d = dc(None, None);
        let pairs = expand_os_pairs(&d, &[], Some(Platform::Android), CoverageStrategy::Min)
            .expect("no-os override SHALL succeed");
        assert_eq!(
            pairs,
            vec![(Platform::Android, None)],
            "override SHALL collapse no-os default to the forced platform"
        );
    }

    // 24. `os = "any"` expands to both platforms, any version.
    #[test]
    fn expand_os_pairs_any_expands_both_platforms() {
        let d = dc(Some(vec!["any"]), None);
        let pairs =
            expand_os_pairs(&d, &[], None, CoverageStrategy::Min).expect("`any` SHALL succeed");
        assert_eq!(pairs.len(), 2, "`any` SHALL emit both platforms");
        assert!(
            pairs.iter().all(|(_, v)| v.is_none()),
            "`any` SHALL pin no version"
        );
    }

    // 25. Bare `os = "android"` → one Android pair with no version.
    #[test]
    fn expand_os_pairs_bare_platform_name() {
        let d = dc(Some(vec!["android"]), None);
        let pairs = expand_os_pairs(&d, &[], None, CoverageStrategy::Min)
            .expect("bare platform SHALL succeed");
        assert_eq!(
            pairs,
            vec![(Platform::Android, None)],
            "bare `android` SHALL emit one Android pair, any version"
        );
    }

    // 26. Unrecognised os constraint → error.
    #[test]
    fn expand_os_pairs_unrecognised_errors() {
        let d = dc(Some(vec!["windows"]), None);
        let result = expand_os_pairs(&d, &[], None, CoverageStrategy::Min);
        assert!(result.is_err(), "unrecognised os SHALL error");
        let msg = format!("{}", result.expect_err("expected error"));
        assert!(
            msg.contains("windows"),
            "error SHALL include the offending value: {msg}"
        );
    }

    // 27. `ios:latest` with no matching iOS device in snapshot → falls back
    //     to an abstract Latest pair (scheduler retries at execute time).
    #[test]
    fn expand_os_pairs_latest_empty_snapshot_falls_back_to_abstract() {
        let d = dc(Some(vec!["ios:latest"]), None);
        let pairs = expand_os_pairs(&d, &[], None, CoverageStrategy::Min)
            .expect("latest with empty snapshot SHALL succeed (abstract fallback)");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].0, Platform::Ios);
        assert!(
            matches!(pairs[0].1, Some(OsVersionSpec::Latest { .. })),
            "no matching majors SHALL keep an abstract Latest spec for execute-time retry"
        );
    }

    // ── default_any_booted_requirements ─────────────────────────────

    // 28. Platform override filters the default booted boxes to the chosen
    //     platform even when both are booted.
    #[test]
    fn default_any_booted_requirements_respects_override() {
        let snap = vec![
            mk_device("iPhone", "u1", Platform::Ios, 26, DeviceType::Phone, true),
            mk_device(
                "Pixel",
                "u2",
                Platform::Android,
                34,
                DeviceType::Phone,
                true,
            ),
        ];
        let reqs = default_any_booted_requirements(&snap, Some(Platform::Android))
            .expect("override with a booted match SHALL succeed");
        assert_eq!(
            reqs.len(),
            1,
            "override SHALL keep only the forced platform"
        );
        assert_eq!(reqs[0].platform, Some(Platform::Android));
        assert_eq!(
            reqs[0].physical, None,
            "a flow with no devices block never stated a shape, so the default \
             box SHALL accept either"
        );
    }

    // 29. Override to a platform with no booted device → error.
    #[test]
    fn default_any_booted_requirements_override_no_match_errors() {
        let snap = vec![mk_device(
            "iPhone",
            "u1",
            Platform::Ios,
            26,
            DeviceType::Phone,
            true,
        )];
        let result = default_any_booted_requirements(&snap, Some(Platform::Android));
        assert!(
            result.is_err(),
            "override to a platform with no booted device SHALL error"
        );
    }

    // ── session open: pick_project_apps, summaries ───────────────────

    fn bundle_of(apps: &[ProjectAppConfig], name: &str) -> Option<String> {
        apps.iter()
            .find(|a| a.name == name)
            .and_then(|a| a.bundle_for("ios").ok().flatten().map(str::to_string))
    }

    #[test]
    fn a_session_pick_takes_the_entry_with_no_profile_whatever_the_order() {
        let proj = vec![
            papp_p("app", "com.example.eas", Some("e.sh"), Some("eas")),
            papp_p("app", "com.example.default", Some("s.sh"), None),
        ];
        let picked = pick_project_apps(&proj, None, Some("app")).expect("SHALL pick");
        assert_eq!(picked.len(), 1);
        assert_eq!(
            bundle_of(&picked, "app").as_deref(),
            Some("com.example.default")
        );
    }

    #[test]
    fn a_session_pick_takes_the_named_profile_entry() {
        let proj = vec![
            papp_p("app", "com.example.default", Some("s.sh"), None),
            papp_p("app", "com.example.eas", Some("e.sh"), Some("eas")),
            papp_p("other", "com.example.other", None, None),
        ];
        let picked = pick_project_apps(&proj, Some("eas"), Some("app")).expect("SHALL pick");
        assert_eq!(
            bundle_of(&picked, "app").as_deref(),
            Some("com.example.eas")
        );
        assert_eq!(
            bundle_of(&picked, "other").as_deref(),
            Some("com.example.other"),
            "an app without the profile keeps its default entry"
        );
    }

    #[test]
    fn a_session_pick_refuses_a_profile_the_target_app_lacks() {
        let proj = vec![
            papp_p("app", "com.example.default", None, None),
            papp_p("app", "com.example.eas", None, Some("eas")),
            papp_p("other", "com.example.other", None, Some("ci")),
        ];
        let err = pick_project_apps(&proj, Some("ci"), Some("app"))
            .expect_err("app has no ci entry")
            .to_string();
        assert_eq!(err, "app \"app\" has no profile \"ci\"; its profiles: eas");
    }

    #[test]
    fn a_session_pick_without_a_target_refuses_a_profile_no_app_has() {
        let proj = vec![
            papp_p("app", "com.example.default", None, None),
            papp_p("app", "com.example.eas", None, Some("eas")),
            papp_p("other", "com.example.other", None, None),
        ];
        let err = pick_project_apps(&proj, Some("staging"), None)
            .expect_err("no app has staging")
            .to_string();
        assert_eq!(
            err,
            "unknown profile \"staging\"; profiles by app: app (eas); other (none)"
        );
    }

    #[test]
    fn a_session_pick_refuses_an_app_with_only_profile_entries_and_no_profile() {
        let proj = vec![papp_p("app", "com.example.eas", None, Some("eas"))];
        let err = pick_project_apps(&proj, None, Some("app"))
            .expect_err("no default entry")
            .to_string();
        assert!(err.contains("only profile entries (eas)"), "{err}");
    }

    #[test]
    fn a_session_pick_refuses_a_duplicate_entry() {
        let proj = vec![
            papp_p("app", "com.example.a", None, Some("eas")),
            papp_p("app", "com.example.b", None, Some("eas")),
        ];
        assert!(pick_project_apps(&proj, Some("eas"), Some("app")).is_err());
    }

    #[test]
    fn a_summary_lists_platforms_install_scripts_and_profiles() {
        let mut ios_only = papp_p("b", "com.example.x", None, None);
        ios_only.bundle = Some(golem_parser::BundleId::PerPlatform {
            ios: Some("com.example.b".into()),
            android: None,
        });
        let proj = vec![
            papp_p("app", "com.example.default", Some("s.sh"), None),
            papp_p("app", "com.example.eas", Some("e.sh"), Some("eas")),
            papp_p("app", "com.example.staging", None, Some("staging")),
            ios_only,
        ];
        let got = summarize_apps(None, &[], &proj);
        assert_eq!(
            got,
            vec![
                AppSummary {
                    name: "app".into(),
                    platforms: vec!["ios", "android"],
                    install_script: vec!["ios", "android"],
                    profiles: vec!["eas".into(), "staging".into()],
                    default: true,
                },
                AppSummary {
                    name: "b".into(),
                    platforms: vec!["ios"],
                    install_script: vec![],
                    profiles: vec![],
                    default: true,
                },
            ]
        );
    }

    #[test]
    fn a_flow_summary_has_only_its_apps_and_their_flow_only_profiles() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_flow(
            dir.path(),
            "f.test.toml",
            r#"
[flow]
name = "f"

[[flow.apps]]
name = "app"

[[flow.apps]]
name = "app"
profile = "preview"
bundle = "com.example.preview"
"#,
        );
        let proj = vec![
            papp_p("app", "com.example.default", Some("s.sh"), None),
            papp_p("app", "com.example.eas", Some("e.sh"), Some("eas")),
            papp_p("unused", "com.example.unused", None, Some("ci")),
        ];
        let got = flow_app_summaries(&path, &proj).expect("SHALL summarize");
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].name, "app");
        assert_eq!(got[0].profiles, vec!["preview".to_string(), "eas".into()]);
        assert!(check_profile_known("preview", &got).is_ok());
        let err = check_profile_known("ci", &got)
            .expect_err("ci is not the flow's")
            .to_string();
        assert_eq!(
            err,
            "unknown profile \"ci\"; profiles by app: app (preview, eas)"
        );
    }
}
