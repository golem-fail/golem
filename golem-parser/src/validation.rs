use crate::{BranchCondition, FlowFile, Step};
use std::collections::HashSet;

/// One structural problem found by [`validate_flow`]: a human-readable
/// `message` plus a `kind` a caller can match on to decide severity or
/// filter known-acceptable cases.
#[derive(Debug, Clone)]
pub struct ValidationError {
    pub message: String,
    pub kind: ValidationErrorKind,
}

/// Category of a [`ValidationError`], covering the structural checks
/// `validate_flow` runs: dangling references (unknown action, bad `goto`/
/// start block, duplicate block names), malformed branch conditions, and
/// invalid option values.
#[derive(Debug, Clone, PartialEq)]
pub enum ValidationErrorKind {
    MissingDevices,
    UnknownAction,
    InvalidGotoTarget,
    InvalidStartBlock,
    /// A block's `next` names no block.
    InvalidNextTarget,
    /// A block's `for_each` is not `"data"`, the one table a block iterates.
    InvalidForEach,
    /// A block's `max_iterations` is 0.
    InvalidMaxIterations,
    DuplicateBlockName,
    InvalidOnFail,
    MissingGoto,
    ConflictingBranchCondition,
    MissingComparison,
    InvalidConcurrency,
    /// A selector was given to an action that operates on the currently
    /// focused element (e.g. `backspace`), where it can't be honored reliably.
    SelectorNotAllowed,
    /// A `permissions` map entry has an invalid mode for its permission
    /// (e.g. `camera = "limited"`) or uses the removed `location-always` key.
    InvalidPermission,
    /// An action is missing a parameter it cannot run without (e.g.
    /// `open_link` with no `url`).
    MissingParam,
    /// `type` given its text in `text`, which is a selector key; the text
    /// to type goes in `input`.
    TypeTextNotInput,
    /// A step's `secret` is not `true` or a list of paths, or the step
    /// saves nothing (`save_to`) for it to tag.
    InvalidSecret,
    /// A branch arm with no condition (the else) is not the last arm, or the
    /// block also has `next`, which is the else too.
    InvalidElse,
    /// `timeout` on an `if_var` arm, which is always instant.
    InvalidBranchTimeout,
    /// An app's per-platform bundle table has no id for a platform its
    /// devices run on.
    MissingBundle,
}

/// Every action a step may name.
///
/// Alphabetical, and kept honest by
/// `golem_runner::actions::tests::actions_reference_doc_lists_every_action`,
/// which compares this list against the runner's dispatch arms, the browser
/// crate's own dispatch, and `docs/actions-reference.md`. It had drifted 27
/// actions behind before that check existed — every `browse_*`, plus
/// `accept_alert`, `double_tap`, `gesture` and `pinch` — which nothing
/// noticed because `validate_flow` had no caller.
///
/// `load_mixin` is here but is not a dispatch arm: the parser expands it
/// into the referenced mixin's steps before anything runs.
const KNOWN_ACTIONS: &[&str] = &[
    "add_media",
    "assert_alert",
    "assert_no_alert",
    "assert_not_visible",
    "assert_visible",
    "await_email",
    "backspace",
    "clear_text",
    "bash",
    "clear_data",
    "create_inbox",
    "delete_http",
    "dismiss_alert",
    "fail",
    "get_http",
    "hide_keyboard",
    "launch",
    "load_fixture",
    "load_mixin",
    "long_press",
    "open_link",
    "patch_http",
    "post_http",
    "press",
    "push_notification",
    "put_http",
    "read",
    "rotate",
    "run",
    "screenshot",
    "scroll",
    "set_dark_mode",
    "set_location",
    "stop",
    "swipe",
    "tap",
    "type",
    "accept_alert",
    "browse_assert_exists",
    "browse_assert_not_exists",
    "browse_assert_text",
    "browse_close",
    "browse_execute_js",
    "browse_get_cookie",
    "browse_get_local_storage",
    "browse_get_session_storage",
    "browse_mcp_call",
    "browse_mcp_list_tools",
    "browse_navigate",
    "browse_read",
    "browse_screenshot",
    "browse_scroll_by",
    "browse_scroll_to",
    "browse_select",
    "browse_set_cookie",
    "browse_set_local_storage",
    "browse_set_session_storage",
    "browse_tap",
    "browse_type",
    "browse_wait_exists",
    "browse_wait_not_exists",
    "double_tap",
    "gesture",
    "pinch",
];

const VALID_ON_FAIL: &[&str] = &["error", "warn", "ignore"];

/// Parameters an action cannot run without, keyed by action.
///
/// Presence only: the runner checks each value's type when the step runs,
/// after `${var}` interpolation. Kept in sync with the runner's
/// "`<action>` action requires '`<param>`'" errors by
/// `golem_runner::actions::tests::required_params_match_the_runner`.
pub const REQUIRED_PARAMS: &[(&str, &[&str])] = &[
    ("add_media", &["path"]),
    ("await_email", &["inbox"]),
    ("bash", &["run"]),
    ("create_inbox", &["provider", "save_to"]),
    ("delete_http", &["url"]),
    ("get_http", &["url"]),
    ("load_fixture", &["fixture", "as"]),
    ("open_link", &["url"]),
    ("patch_http", &["url"]),
    ("post_http", &["url"]),
    ("press", &["button"]),
    ("put_http", &["url"]),
    ("run", &["script"]),
    ("set_dark_mode", &["enabled"]),
    ("set_location", &["latitude", "longitude"]),
    ("type", &["input"]),
];

/// Whether `action` is one a step may name.
pub(crate) fn is_known_action(action: &str) -> bool {
    KNOWN_ACTIONS.contains(&action)
}

/// Every action a step may name, alphabetical within each group.
pub fn known_actions() -> &'static [&'static str] {
    KNOWN_ACTIONS
}

/// The known action within one edit of `action`, when exactly one is.
pub(crate) fn nearest_action(action: &str) -> Option<&'static str> {
    let near: Vec<&str> = KNOWN_ACTIONS
        .iter()
        .copied()
        .filter(|a| within_one_edit(a, action))
        .collect();
    match near.as_slice() {
        [only] => Some(only),
        _ => None,
    }
}

/// The parameters `action` cannot run without. Empty for an action with
/// none, or one golem does not know.
pub fn required_params(action: &str) -> &'static [&'static str] {
    REQUIRED_PARAMS
        .iter()
        .find(|(a, _)| *a == action)
        .map_or(&[], |(_, params)| params)
}

/// The required parameters of `step`'s action that `step` does not set.
pub(crate) fn missing_params(step: &Step) -> Vec<&'static str> {
    required_params(&step.action)
        .iter()
        .copied()
        .filter(|p| match *p {
            // A named field, so serde consumed it before `params`.
            "save_to" => step.save_to.is_none(),
            "input" => step.input.is_none(),
            _ => !step.params.contains_key(*p),
        })
        .collect()
}

/// The checks `validate_flow` runs on each step, except unknown keys,
/// which a flow reports as warnings through [`lint_unknown_step_fields`].
pub(crate) fn validate_step(step: &Step) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    // 2. Unknown action
    if !is_known_action(&step.action) {
        errors.push(ValidationError {
            message: format!("Unknown action '{}'", step.action),
            kind: ValidationErrorKind::UnknownAction,
        });
    }

    // 6. Invalid if_fail
    if let Some(ref if_fail) = step.if_fail {
        if !VALID_ON_FAIL.contains(&if_fail.as_str()) {
            errors.push(ValidationError {
                message: format!(
                    "Invalid if_fail value '{if_fail}', expected one of: error, warn, ignore"
                ),
                kind: ValidationErrorKind::InvalidOnFail,
            });
        }
    }

    // 11. `backspace` operates on the focused field — a selector
    //     can't be honored reliably (a tap-to-focus mis-places the
    //     caret; there's no cross-platform move-to-end), so reject it.
    if matches!(step.action.as_str(), "backspace" | "clear_text") && step.has_element_selector() {
        errors.push(ValidationError {
            message: format!(
                "{} does not take a selector — it deletes from the \
                 currently focused field; type or tap the field first",
                step.action
            ),
            kind: ValidationErrorKind::SelectorNotAllowed,
        });
    }

    // 13. `secret` tags what the step saves, or what `load_fixture` loads.
    if let Some(secret) = step.params.get("secret") {
        let shape_ok = match secret {
            toml::Value::Boolean(_) => true,
            toml::Value::Array(paths) => paths.iter().all(toml::Value::is_str),
            _ => false,
        };
        if !shape_ok {
            errors.push(ValidationError {
                message: format!(
                    "{}: secret must be true or a list of paths, such as [\"token\"]",
                    step.action
                ),
                kind: ValidationErrorKind::InvalidSecret,
            });
        } else if step.save_to.is_none() && step.action != "load_fixture" {
            errors.push(ValidationError {
                message: format!(
                    "{}: secret tags the value that save_to saves, and the step has no save_to",
                    step.action
                ),
                kind: ValidationErrorKind::InvalidSecret,
            });
        }
    }

    // 14. `text` on `type`: the text to type goes in `input`, and the field
    //     is targeted with `on_text`. Other actions take a `text` parameter,
    //     so the unknown-key lint lets it through.
    let type_text = step.action == "type" && step.params.contains_key("text");
    if type_text {
        errors.push(ValidationError {
            message: "type takes the text to type in 'input', not 'text'; \
                      select the field with an on_* key, such as on_text"
                .to_string(),
            kind: ValidationErrorKind::TypeTextNotInput,
        });
    }

    // 12. A required parameter is missing.
    for param in missing_params(step) {
        if type_text && param == "input" {
            continue;
        }
        errors.push(ValidationError {
            message: format!("{} requires '{param}'", step.action),
            kind: ValidationErrorKind::MissingParam,
        });
    }

    errors
}

/// A `within = { ... }` setting that won't actually constrain the step.
/// Returned by `lint_within_no_op`: a warning, which `golem check
/// --deny-warnings` makes an error.
#[derive(Debug, Clone)]
pub struct WithinNoOpIssue {
    pub block_name: Option<String>,
    pub step_index: usize,
    pub action: String,
}

/// A `push_notification` step in a flow that *could* be scheduled
/// against a physical device — the action is sim/emu-only on both
/// platforms (see `golem-driver/src/{ios,android}.rs::push_notification`)
/// and would error at runtime there. A warning, which `golem check
/// --deny-warnings` makes an error.
#[derive(Debug, Clone)]
pub struct PushNotificationPhysIssue {
    pub block_name: Option<String>,
    pub step_index: usize,
    pub app_name: String,
}

/// A step param key that reads like a field golem would have used, but
/// isn't one — so serde swept it into the open `params` map and nothing
/// ever looked at it.
#[derive(Debug, Clone)]
pub struct UnknownStepFieldIssue {
    pub block_name: Option<String>,
    pub step_index: usize,
    pub action: String,
    /// The key as written.
    pub key: String,
    /// The single field within one edit of `key`, when there is exactly
    /// one. Absent for an `on_*` key that resembles nothing.
    pub suggestion: Option<String>,
}

/// Every named field on [`Step`], as spelled in TOML.
///
/// The destructure is the point: `Step` is matched exhaustively with no
/// `..`, so adding a field fails to compile until it is listed here. The
/// alternative — a hand-kept array — drifts the moment someone adds a
/// field, and it drifts silently, which is the exact failure this lint
/// exists to catch.
fn step_field_names() -> &'static [&'static str] {
    #[allow(clippy::no_effect_underscore_binding)]
    fn _exhaustive(step: &Step) {
        let Step {
            action: _,
            on_text: _,
            on_accessibility_label: _,
            on_index: _,
            on_enabled: _,
            on_checked: _,
            on_clickable: _,
            on_below: _,
            on_above: _,
            on_right_of: _,
            on_left_of: _,
            on: _,
            input: _,
            if_fail: _,
            save_to: _,
            timeout: _,
            retry: _,
            retry_delay: _,
            app: _,
            restart: _,
            auto_scroll: _,
            scroll_timeout: _,
            keep_keyboard: _,
            visibility_percentage: _,
            within: _,
            start: _,
            end: _,
            points: _,
            duration: _,
            scale: _,
            rotation: _,
            velocity: _,
            fingers: _,
            params: _,
        } = step;
    }
    &[
        "action",
        "on_text",
        "on_accessibility_label",
        "on_index",
        "on_enabled",
        "on_checked",
        "on_clickable",
        "on_below",
        "on_above",
        "on_right_of",
        "on_left_of",
        "on",
        // `on`'s TOML alias — a step may spell the grouped selector either way.
        "to",
        "input",
        "if_fail",
        "save_to",
        "timeout",
        "retry",
        "retry_delay",
        "app",
        "restart",
        "auto_scroll",
        "scroll_timeout",
        "keep_keyboard",
        "visibility_percentage",
        "within",
        "start",
        "end",
        "points",
        "duration",
        "scale",
        "rotation",
        "velocity",
        "fingers",
    ]
}

/// True when `a` and `b` are within one insertion, deletion or
/// substitution. Bounded rather than a full edit distance because that is
/// all the lint acts on, and a length gap over one settles it immediately.
fn within_one_edit(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    if long.len() - short.len() > 1 {
        return false;
    }
    let mut i = 0;
    let mut j = 0;
    let mut edited = false;
    while i < long.len() && j < short.len() {
        if long[i] == short[j] {
            i += 1;
            j += 1;
            continue;
        }
        if edited {
            return false;
        }
        edited = true;
        // Same length → substitution advances both; otherwise the extra
        // character belongs to the longer string alone.
        if long.len() == short.len() {
            j += 1;
        }
        i += 1;
    }
    true
}

/// Flag step keys that landed in the catch-all `params` map but look like
/// they were meant to be step fields.
///
/// `Step` ends in `#[serde(flatten)] params`, the open map action
/// parameters arrive through, so `deny_unknown_fields` is not available
/// here the way it is on the selector structs (#32) — an unrecognised key
/// is indistinguishable, to serde, from a parameter golem does not model.
/// The cost of that is silent: `on_text = "Save", on_indx = 2` drops the
/// disambiguator and resolves against every "Save" on screen, and
/// `on_tex = "Save"` alone leaves the step with no criteria at all —
/// which matches the FIRST element in the tree, because
/// `matches_selector` only tests the criteria that are set. Both pass.
///
/// Two rules, in decreasing confidence:
///
/// 1. `on_` is golem's prefix. Every action is in `KNOWN_ACTIONS` and the
///    parameter vocabulary is golem's own, so an `on_*` key that is not a
///    flat selector cannot be a legitimate parameter — it is a typo.
/// 2. Any other key within one edit of a field name, when exactly one
///    field is that close. Ties are left alone rather than guessed at.
pub fn lint_unknown_step_fields(flow: &FlowFile) -> Vec<UnknownStepFieldIssue> {
    let mut issues = Vec::new();
    for block in &flow.block {
        for (idx, step) in block.steps.iter().enumerate() {
            for (key, suggestion) in unknown_step_keys(step) {
                issues.push(UnknownStepFieldIssue {
                    block_name: block.name.clone(),
                    step_index: idx,
                    action: step.action.clone(),
                    key,
                    suggestion,
                });
            }
        }
    }
    issues
}

/// The keys of `step` that [`lint_unknown_step_fields`] flags, sorted,
/// each with its suggested field when there is one.
pub(crate) fn unknown_step_keys(step: &Step) -> Vec<(String, Option<String>)> {
    let fields = step_field_names();
    // Sorted so the warnings a flow produces don't reorder between
    // runs — params is a HashMap.
    let mut keys: Vec<&String> = step.params.keys().collect();
    keys.sort();
    let mut found = Vec::new();
    for key in keys {
        let near: Vec<&str> = fields
            .iter()
            .copied()
            .filter(|f| within_one_edit(f, key))
            .collect();
        let suggestion = match near.as_slice() {
            [only] => Some((*only).to_string()),
            _ => None,
        };
        // A correctly spelled flat selector is a named field, so
        // serde consumed it and it is not in `params` at all — the
        // bare prefix is enough, and an exemption list here would be
        // a condition that can never be false.
        let is_stray_on = key.starts_with("on_");
        if !is_stray_on && suggestion.is_none() {
            continue;
        }
        found.push((key.clone(), suggestion));
    }
    found
}

/// `push_notification` is sim/emu-only on both platforms. Flag any flow
/// whose app could be scheduled onto real hardware AND uses the action —
/// the runtime would bail on the phys-device run.
///
/// "Could be scheduled onto real hardware" is `hardware = "real"`, the
/// array form `["virtual", "real"]`, *or* `hardware` left unspecified —
/// an unspecified `hardware` accepts either shape, so an app with a phone
/// attached can land on it. An app with no `[[flow.apps.devices]]` block
/// at all is unspecified too, and counts for the same reason.
///
/// This is a warning rather than an error precisely because the phys run
/// is only possible, not certain: the picker prefers virtual, so most
/// such flows never touch hardware. Silencing it is a one-line
/// `hardware = "virtual"`, which is also the honest declaration.
pub fn lint_push_notification_phys(flow: &FlowFile) -> Vec<PushNotificationPhysIssue> {
    // Apps whose device constraints permit real hardware — including by
    // saying nothing, since an absent `hardware` no longer pins virtual.
    let phys_capable_apps: Vec<&str> = flow
        .flow
        .apps
        .iter()
        .filter(|app| {
            app.devices.is_empty()
                || app.devices.iter().any(|dc| match &dc.hardware {
                    None => true,
                    Some(h) => h.to_vec().iter().any(|v| v == "real"),
                })
        })
        .map(|app| app.name.as_str())
        .collect();
    if phys_capable_apps.is_empty() {
        return Vec::new();
    }
    let mut issues = Vec::new();
    for block in &flow.block {
        for (idx, step) in block.steps.iter().enumerate() {
            if step.action != "push_notification" {
                continue;
            }
            // Resolve step's app target — `step.app` overrides flow-
            // default (the first [[flow.apps]] entry).
            let target = step
                .app
                .as_deref()
                .or_else(|| flow.flow.apps.first().map(|a| a.name.as_str()));
            let Some(target) = target else {
                continue;
            };
            if phys_capable_apps.contains(&target) {
                issues.push(PushNotificationPhysIssue {
                    block_name: block.name.clone(),
                    step_index: idx,
                    app_name: target.to_string(),
                });
            }
        }
    }
    issues
}

/// `within` is consumed by `scroll` and by any step that has
/// `auto_scroll = true` (the resolver uses it to constrain scroll-into-
/// view to the container). On any other step it's silently dropped —
/// most often a footgun for swipes ported from a scroll snippet.
/// Two arms of one block with the same condition and timeout: the second
/// can never win.
#[derive(Debug, Clone, PartialEq)]
pub struct DuplicateArmIssue {
    pub block_name: Option<String>,
    /// 1-based arm numbers.
    pub first: usize,
    pub second: usize,
    pub condition: String,
}

pub fn lint_duplicate_branch_arms(flow: &FlowFile) -> Vec<DuplicateArmIssue> {
    let mut out = Vec::new();
    for block in &flow.block {
        for (j, b) in block.branch.iter().enumerate() {
            let same = |a: &BranchCondition| {
                BranchCondition {
                    goto: String::new(),
                    ..a.clone()
                } == BranchCondition {
                    goto: String::new(),
                    ..b.clone()
                }
            };
            if let Some(i) = block.branch[..j].iter().position(same) {
                if !b.is_else() {
                    out.push(DuplicateArmIssue {
                        block_name: block.name.clone(),
                        first: i + 1,
                        second: j + 1,
                        condition: b.describe(),
                    });
                }
            }
        }
    }
    out
}

pub fn lint_within_no_op(flow: &FlowFile) -> Vec<WithinNoOpIssue> {
    let mut issues = Vec::new();
    for block in &flow.block {
        for (idx, step) in block.steps.iter().enumerate() {
            if step.within.is_none() {
                continue;
            }
            let consumed = step.action == "scroll" || step.auto_scroll == Some(true);
            if !consumed {
                issues.push(WithinNoOpIssue {
                    block_name: block.name.clone(),
                    step_index: idx,
                    action: step.action.clone(),
                });
            }
        }
    }
    issues
}

/// Validate a parsed FlowFile for structural correctness.
pub fn validate_flow(flow: &FlowFile) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    // 1. Missing devices on app
    for app in &flow.flow.apps {
        if app.devices.is_empty() {
            errors.push(ValidationError {
                message: format!("App '{}' has no device constraints", app.name),
                kind: ValidationErrorKind::MissingDevices,
            });
        }
        if let Some(bundle) = &app.bundle {
            let mut missing: Vec<String> = app
                .devices
                .iter()
                .filter_map(|d| d.os.as_ref())
                .flat_map(|os| os.to_vec())
                .filter_map(|os| {
                    let platform = os.split(':').next().unwrap_or_default().to_string();
                    let known = platform == "ios" || platform == "android";
                    (known && bundle.for_platform(&platform).is_none()).then_some(platform)
                })
                .collect();
            missing.sort();
            missing.dedup();
            for platform in missing {
                errors.push(ValidationError {
                    message: format!(
                        "App '{}' runs on {platform}, but its bundle table has no {platform} id",
                        app.name
                    ),
                    kind: ValidationErrorKind::MissingBundle,
                });
            }
        }
        // Launch-time permission map: mode must be valid for the permission.
        for (permission, mode) in &app.permissions {
            if let Err(message) = crate::permissions::validate_permission_entry(permission, mode) {
                errors.push(ValidationError {
                    message: format!("App '{}': {message}", app.name),
                    kind: ValidationErrorKind::InvalidPermission,
                });
            }
        }
    }

    // 10. Concurrency options, if set, SHALL be >= 1 — a value of 0 would
    //     deadlock the parallel executor's semaphore (zero permits).
    if let Some(ref opts) = flow.flow.options {
        if opts.max_concurrency == Some(0) {
            errors.push(ValidationError {
                message: "max_concurrency SHALL be >= 1 (0 would deadlock the executor)"
                    .to_string(),
                kind: ValidationErrorKind::InvalidConcurrency,
            });
        }
        if opts.suite_concurrency == Some(0) {
            errors.push(ValidationError {
                message: "suite_concurrency SHALL be >= 1 (0 would deadlock the executor)"
                    .to_string(),
                kind: ValidationErrorKind::InvalidConcurrency,
            });
        }
    }

    // Collect named blocks for reference checks
    let mut block_names: HashSet<&str> = HashSet::new();
    let mut seen_names: HashSet<&str> = HashSet::new();

    // 5. Duplicate block names
    for block in &flow.block {
        if let Some(ref name) = block.name {
            if !seen_names.insert(name.as_str()) {
                errors.push(ValidationError {
                    message: format!("Duplicate block name '{name}'"),
                    kind: ValidationErrorKind::DuplicateBlockName,
                });
            }
            block_names.insert(name.as_str());
        }
    }

    // 4. Start block doesn't exist
    if let Some(ref start) = flow.flow.start {
        if !block_names.contains(start.as_str()) {
            errors.push(ValidationError {
                message: format!("Start block '{start}' does not exist"),
                kind: ValidationErrorKind::InvalidStartBlock,
            });
        }
    }

    // Iterate blocks for step and branch validation
    for block in &flow.block {
        for step in &block.steps {
            errors.extend(validate_step(step));
        }

        // Branch validation
        for branch in &block.branch {
            validate_branch(branch, &block_names, &mut errors);
        }

        let name = block.name.as_deref().unwrap_or("<unnamed>");
        let last = block.branch.len().saturating_sub(1);
        for (i, arm) in block.branch.iter().enumerate() {
            if arm.is_else() && i != last {
                errors.push(ValidationError {
                    message: format!(
                        "Block '{name}': branch arm {} has no condition, so it is the else and SHALL be the last arm; the arms after it never run",
                        i + 1
                    ),
                    kind: ValidationErrorKind::InvalidElse,
                });
            }
            if arm.is_else() && block.next.is_some() {
                errors.push(ValidationError {
                    message: format!(
                        "Block '{name}': has both a branch arm with no condition and next; each is the else when no arm matches, so keep one"
                    ),
                    kind: ValidationErrorKind::InvalidElse,
                });
            }
            if arm.if_var.is_some() && arm.timeout.is_some() {
                errors.push(ValidationError {
                    message: format!(
                        "Block '{name}': branch arm {} ({}) has a timeout; an if_var arm is checked at once, so remove it",
                        i + 1,
                        arm.describe()
                    ),
                    kind: ValidationErrorKind::InvalidBranchTimeout,
                });
            }
        }
        if block.max_iterations == Some(0) {
            errors.push(ValidationError {
                message: format!(
                    "Block '{name}': max_iterations SHALL be >= 1 (0 would fail the block's first run)"
                ),
                kind: ValidationErrorKind::InvalidMaxIterations,
            });
        }
        if let Some(next) = &block.next {
            if !block_names.contains(next.as_str()) {
                errors.push(ValidationError {
                    message: format!("Block '{name}': next block '{next}' does not exist"),
                    kind: ValidationErrorKind::InvalidNextTarget,
                });
            }
        }
        if let Some(target) = block.for_each.as_deref().filter(|t| *t != "data") {
            errors.push(ValidationError {
                message: format!(
                    "Block '{name}': for_each = \"{target}\" is not supported; only \"data\" (the flow's [[data]] rows)"
                ),
                kind: ValidationErrorKind::InvalidForEach,
            });
        }
    }

    errors
}

fn validate_branch(
    branch: &BranchCondition,
    block_names: &HashSet<&str>,
    errors: &mut Vec<ValidationError>,
) {
    // 3. Goto target doesn't exist
    if !block_names.contains(branch.goto.as_str()) {
        errors.push(ValidationError {
            message: format!("Goto target '{}' does not exist", branch.goto),
            kind: ValidationErrorKind::InvalidGotoTarget,
        });
    }

    // 7. Missing goto — already required by struct, but validate non-empty
    if branch.goto.is_empty() {
        errors.push(ValidationError {
            message: "Branch condition has empty goto".to_string(),
            kind: ValidationErrorKind::MissingGoto,
        });
    }

    // 8. Conflicting branch condition — one condition per arm
    let conditions = [
        branch.if_visible.is_some(),
        branch.if_not_visible.is_some(),
        branch.if_alert.is_some(),
        branch.if_var.is_some(),
    ]
    .into_iter()
    .filter(|c| *c)
    .count();
    if conditions > 1 {
        errors.push(ValidationError {
            message: format!(
                "Branch arm ({}) has more than one condition (if_visible, if_not_visible, if_alert, if_var); give each its own arm",
                branch.describe()
            ),
            kind: ValidationErrorKind::ConflictingBranchCondition,
        });
    }

    // 9. Missing comparison — if_var without equals, matches, or gte
    if branch.if_var.is_some()
        && branch.equals.is_none()
        && branch.matches.is_none()
        && branch.gte.is_none()
    {
        errors.push(ValidationError {
            message: "if_var without a comparison (equals, matches, or gte)".to_string(),
            kind: ValidationErrorKind::MissingComparison,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_flow;

    fn bundle_errors(bundle: &str, oses: &str) -> Vec<String> {
        let flow = parse_flow(&format!(
            r#"
[flow]
name = "b"
[[flow.apps]]
name = "app"
bundle = {bundle}
devices = [{oses}]

[[block]]
name = "start"
steps = [{{ action = "screenshot" }}]
"#
        ))
        .expect("parse");
        validate_flow(&flow)
            .into_iter()
            .filter(|e| e.kind == ValidationErrorKind::MissingBundle)
            .map(|e| e.message)
            .collect()
    }

    #[test]
    fn a_bundle_table_needs_an_id_for_each_platform_the_app_runs_on() {
        let table = r#"{ ios = "com.example.app" }"#;
        assert_eq!(
            bundle_errors(
                table,
                r#"{ os = "ios:latest" }, { os = ["android:34", "android:35"] }"#
            ),
            vec!["App 'app' runs on android, but its bundle table has no android id"]
        );
        assert!(bundle_errors(table, r#"{ os = "ios:latest" }"#).is_empty());
        assert!(bundle_errors(r#""com.example.app""#, r#"{ os = "android" }"#).is_empty());
    }

    fn branch_flow(block_extra: &str, branch: &str) -> FlowFile {
        parse_flow(&format!(
            r#"
[flow]
name = "b"
[[flow.apps]]
name = "app"
bundle = "x"
[[flow.apps.devices]]
os = "ios"

[[block]]
name = "start"
steps = [{{ action = "screenshot" }}]
{block_extra}
branch = [{branch}]

[[block]]
name = "a"
steps = [{{ action = "screenshot" }}]

[[block]]
name = "b"
steps = [{{ action = "screenshot" }}]
"#
        ))
        .expect("parse")
    }

    fn kinds(flow: &FlowFile) -> Vec<ValidationErrorKind> {
        validate_flow(flow).into_iter().map(|e| e.kind).collect()
    }

    #[test]
    fn the_else_arm_is_last_and_not_beside_next() {
        assert_eq!(
            kinds(&branch_flow(
                "",
                r#"{ if_visible = "A", goto = "a" }, { goto = "b" }"#
            )),
            vec![]
        );
        assert_eq!(
            kinds(&branch_flow(
                "",
                r#"{ goto = "b" }, { if_visible = "A", goto = "a" }"#
            )),
            vec![ValidationErrorKind::InvalidElse]
        );
        assert_eq!(
            kinds(&branch_flow(
                "next = \"a\"",
                r#"{ if_visible = "A", goto = "a" }, { goto = "b" }"#
            )),
            vec![ValidationErrorKind::InvalidElse]
        );
        assert_eq!(
            kinds(&branch_flow(
                "next = \"b\"",
                r#"{ if_visible = "A", goto = "a" }"#
            )),
            vec![],
            "next alone SHALL be the else"
        );
    }

    #[test]
    fn an_arm_has_one_condition() {
        assert_eq!(
            kinds(&branch_flow(
                "",
                r#"{ if_visible = "A", if_alert = "*", goto = "a" }"#
            )),
            vec![ValidationErrorKind::ConflictingBranchCondition]
        );
        assert_eq!(
            kinds(&branch_flow(
                "",
                r#"{ if_alert = "*", goto = "a" }, { goto = "b" }"#
            )),
            vec![],
            "if_alert SHALL be a condition, not the else"
        );
    }

    #[test]
    fn a_timeout_on_an_if_var_arm_is_an_error() {
        assert_eq!(
            kinds(&branch_flow(
                "",
                r#"{ if_var = "x", equals = "1", timeout = 5, goto = "a" }"#
            )),
            vec![ValidationErrorKind::InvalidBranchTimeout]
        );
        assert_eq!(
            kinds(&branch_flow(
                "",
                r#"{ if_visible = "A", timeout = 0, goto = "a" }"#
            )),
            vec![]
        );
    }

    #[test]
    fn two_arms_with_the_same_condition_and_timeout_warn() {
        let flow = branch_flow(
            "",
            r#"{ if_visible = "A", goto = "a" }, { if_visible = "B", goto = "b" }, { if_visible = "A", goto = "b" }, { if_visible = "A", timeout = 0, goto = "b" }"#,
        );
        assert_eq!(
            lint_duplicate_branch_arms(&flow),
            vec![DuplicateArmIssue {
                block_name: Some("start".into()),
                first: 1,
                second: 3,
                condition: "if_visible \"A\"".into(),
            }]
        );
    }

    // 1. Valid flow passes validation (empty errors)
    #[test]
    fn valid_flow_passes_validation() {
        let toml_str = r#"
[flow]
name = "valid flow"

[[flow.apps]]
name = "myapp"
bundle = "com.example.app"

[[flow.apps.devices]]
os = "android"

[[block]]
name = "first"

[[block.steps]]
action = "tap"
text = "OK"

[[block]]
name = "second"

[[block.steps]]
action = "swipe"

[[block.branch]]
if_visible = "Welcome"
goto = "first"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert!(errors.is_empty(), "expected no errors, got: {errors:?}");
    }

    // 2. Missing devices on app
    #[test]
    fn missing_devices_on_app() {
        let toml_str = r#"
[flow]
name = "no devices"

[[flow.apps]]
name = "myapp"
bundle = "com.example.app"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, ValidationErrorKind::MissingDevices);
        assert!(errors[0].message.contains("myapp"));
    }

    // 12. A required parameter is missing
    #[test]
    fn missing_required_param() {
        let toml_str = r#"
[flow]
name = "missing param"

[[block]]
steps = [
  { action = "open_link" },
  { action = "open_link", url = "golem://x" },
  { action = "create_inbox", provider = "mailpit" },
]
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let messages: Vec<String> = validate_flow(&flow)
            .into_iter()
            .inspect(|e| assert_eq!(e.kind, ValidationErrorKind::MissingParam))
            .map(|e| e.message)
            .collect();
        assert_eq!(
            messages,
            [
                "open_link requires 'url'",
                "create_inbox requires 'save_to'"
            ]
        );
    }

    #[test]
    fn type_needs_input_and_rejects_text() {
        let toml_str = r#"
[flow]
name = "type"

[[block]]
steps = [
  { action = "type", on_text = "Name" },
  { action = "type", on_text = "Name", text = "abc" },
  { action = "type", on_text = "Name", input = "abc" },
  { action = "type", input = "abc" },
]
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors: Vec<(ValidationErrorKind, String)> = validate_flow(&flow)
            .into_iter()
            .map(|e| (e.kind, e.message))
            .collect();
        assert_eq!(
            errors,
            [
                (
                    ValidationErrorKind::MissingParam,
                    "type requires 'input'".to_string()
                ),
                (
                    ValidationErrorKind::TypeTextNotInput,
                    "type takes the text to type in 'input', not 'text'; \
                     select the field with an on_* key, such as on_text"
                        .to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_secret_must_be_true_or_paths_and_needs_save_to_or_load_fixture() {
        let toml_str = r#"
[flow]
name = "secret"

[[block]]
steps = [
  { action = "bash", run = "echo x", save_to = "a", secret = true },
  { action = "get_http", url = "https://x.test", save_to = "b", secret = ["token", "user.refresh"] },
  { action = "bash", run = "echo x", secret = true },
  { action = "bash", run = "echo x", save_to = "c", secret = "token" },
  { action = "load_fixture", fixture = "/config/staging.json", as = "env", secret = ["api.token"] },
  { action = "load_fixture", fixture = "qa", as = "qa", secret = "token" },
]
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let messages: Vec<String> = validate_flow(&flow)
            .into_iter()
            .inspect(|e| assert_eq!(e.kind, ValidationErrorKind::InvalidSecret))
            .map(|e| e.message)
            .collect();
        assert_eq!(
            messages,
            [
                "bash: secret tags the value that save_to saves, and the step has no save_to",
                "bash: secret must be true or a list of paths, such as [\"token\"]",
                "load_fixture: secret must be true or a list of paths, such as [\"token\"]",
            ]
        );
    }

    // 3. Unknown action "explode"
    #[test]
    fn unknown_action() {
        let toml_str = r#"
[flow]
name = "bad action"

[[block]]

[[block.steps]]
action = "explode"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, ValidationErrorKind::UnknownAction);
        assert!(errors[0].message.contains("explode"));
    }

    // 4. Goto to nonexistent block
    #[test]
    fn goto_nonexistent_block() {
        let toml_str = r#"
[flow]
name = "bad goto"

[[block]]
name = "first"

[[block.branch]]
goto = "nowhere"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, ValidationErrorKind::InvalidGotoTarget);
        assert!(errors[0].message.contains("nowhere"));
    }

    #[test]
    fn a_bad_next_for_each_or_max_iterations_fails() {
        let toml_str = r#"
[flow]
name = "bad next"

[[block]]
name = "main"
next = "nope"

[[block]]
name = "rows"
for_each = "rows"
next = "main"
max_iterations = 0
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        let kinds: Vec<_> = errors.iter().map(|e| e.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                ValidationErrorKind::InvalidNextTarget,
                ValidationErrorKind::InvalidMaxIterations,
                ValidationErrorKind::InvalidForEach
            ],
            "{errors:?}"
        );
        assert!(errors[0].message.contains("'main'") && errors[0].message.contains("'nope'"));
        assert!(errors[2].message.contains("\"rows\""));
    }

    // 5. Start block doesn't exist
    #[test]
    fn start_block_doesnt_exist() {
        let toml_str = r#"
[flow]
name = "bad start"
start = "nonexistent"

[[block]]
name = "first"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, ValidationErrorKind::InvalidStartBlock);
        assert!(errors[0].message.contains("nonexistent"));
    }

    // 6. Duplicate block names
    #[test]
    fn duplicate_block_names() {
        let toml_str = r#"
[flow]
name = "duplicates"

[[block]]
name = "login"

[[block]]
name = "login"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, ValidationErrorKind::DuplicateBlockName);
        assert!(errors[0].message.contains("login"));
    }

    // 7. Invalid if_fail "crash"
    #[test]
    fn invalid_on_fail() {
        let toml_str = r#"
[flow]
name = "bad if_fail"

[[block]]

[[block.steps]]
action = "tap"
if_fail = "crash"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, ValidationErrorKind::InvalidOnFail);
        assert!(errors[0].message.contains("crash"));
    }

    // 8. if_var without comparison
    #[test]
    fn if_var_without_comparison() {
        let toml_str = r#"
[flow]
name = "missing comparison"

[[block]]
name = "check"

[[block.branch]]
if_var = "count"
goto = "check"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, ValidationErrorKind::MissingComparison);
    }

    // 9. Multiple errors returned at once
    #[test]
    fn multiple_errors_at_once() {
        let toml_str = r#"
[flow]
name = "many errors"
start = "nonexistent"

[[flow.apps]]
name = "myapp"
bundle = "com.example.app"

[[block]]
name = "first"

[[block.steps]]
action = "explode"
if_fail = "crash"

[[block]]
name = "first"

[[block.branch]]
goto = "nowhere"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);

        let kinds: Vec<&ValidationErrorKind> = errors.iter().map(|e| &e.kind).collect();

        // Should have: MissingDevices, DuplicateBlockName, InvalidStartBlock,
        // UnknownAction, InvalidOnFail, InvalidGotoTarget
        assert!(
            kinds.contains(&&ValidationErrorKind::MissingDevices),
            "expected MissingDevices, got: {kinds:?}"
        );
        assert!(
            kinds.contains(&&ValidationErrorKind::DuplicateBlockName),
            "expected DuplicateBlockName, got: {kinds:?}"
        );
        assert!(
            kinds.contains(&&ValidationErrorKind::InvalidStartBlock),
            "expected InvalidStartBlock, got: {kinds:?}"
        );
        assert!(
            kinds.contains(&&ValidationErrorKind::UnknownAction),
            "expected UnknownAction, got: {kinds:?}"
        );
        assert!(
            kinds.contains(&&ValidationErrorKind::InvalidOnFail),
            "expected InvalidOnFail, got: {kinds:?}"
        );
        assert!(
            kinds.contains(&&ValidationErrorKind::InvalidGotoTarget),
            "expected InvalidGotoTarget, got: {kinds:?}"
        );

        assert!(
            errors.len() >= 6,
            "expected at least 6 errors, got {}",
            errors.len()
        );
    }

    // 10. Empty goto string is flagged as MissingGoto (and also InvalidGotoTarget,
    //     since "" is never a registered block name)
    #[test]
    fn empty_goto_is_missing_goto() {
        let toml_str = r#"
[flow]
name = "empty goto"

[[block]]
name = "first"

[[block.branch]]
if_visible = "X"
goto = ""
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        let kinds: Vec<&ValidationErrorKind> = errors.iter().map(|e| &e.kind).collect();
        assert!(
            kinds.contains(&&ValidationErrorKind::MissingGoto),
            "empty goto SHALL produce MissingGoto, got: {kinds:?}"
        );
        assert!(
            kinds.contains(&&ValidationErrorKind::InvalidGotoTarget),
            "empty goto SHALL also be an unknown target, got: {kinds:?}"
        );
    }

    // 11. Branch with both a visibility check and if_var conflicts
    #[test]
    fn conflicting_branch_condition_if_visible_and_if_var() {
        let toml_str = r#"
[flow]
name = "conflict"

[[block]]
name = "first"

[[block.branch]]
if_visible = "Welcome"
if_var = "count"
equals = "1"
goto = "first"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        let kinds: Vec<&ValidationErrorKind> = errors.iter().map(|e| &e.kind).collect();
        assert!(
            kinds.contains(&&ValidationErrorKind::ConflictingBranchCondition),
            "visibility + if_var SHALL conflict, got: {kinds:?}"
        );
        // A valid comparison was supplied, so no MissingComparison.
        assert!(
            !kinds.contains(&&ValidationErrorKind::MissingComparison),
            "comparison present SHALL not flag MissingComparison, got: {kinds:?}"
        );
    }

    // 12. if_not_visible also counts as a visibility check for the conflict path
    #[test]
    fn conflicting_branch_condition_if_not_visible_and_if_var() {
        let toml_str = r#"
[flow]
name = "conflict not visible"

[[block]]
name = "first"

[[block.branch]]
if_not_visible = "Spinner"
if_var = "count"
gte = 3
goto = "first"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        let kinds: Vec<&ValidationErrorKind> = errors.iter().map(|e| &e.kind).collect();
        assert!(
            kinds.contains(&&ValidationErrorKind::ConflictingBranchCondition),
            "if_not_visible + if_var SHALL conflict, got: {kinds:?}"
        );
    }

    // 13. if_var with a matches comparison is accepted (no MissingComparison)
    #[test]
    fn if_var_with_matches_comparison_ok() {
        let toml_str = r#"
[flow]
name = "matches ok"

[[block]]
name = "check"

[[block.branch]]
if_var = "status"
matches = "^done$"
goto = "check"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert!(
            errors.is_empty(),
            "if_var + matches SHALL be valid, got: {errors:?}"
        );
    }

    // 14. if_var with a gte comparison is accepted
    #[test]
    fn if_var_with_gte_comparison_ok() {
        let toml_str = r#"
[flow]
name = "gte ok"

[[block]]
name = "check"

[[block.branch]]
if_var = "count"
gte = 5
goto = "check"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        assert!(
            errors.is_empty(),
            "if_var + gte SHALL be valid, got: {errors:?}"
        );
    }

    // 15. lint_within_no_op flags `within` on a non-scroll, non-auto_scroll step
    #[test]
    fn lint_within_flags_non_consuming_step() {
        let toml_str = r#"
[flow]
name = "within no-op"

[[block]]
name = "first"

[[block.steps]]
action = "swipe"
within = { text = "Container" }
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_within_no_op(&flow);
        assert_eq!(issues.len(), 1, "swipe with within SHALL be flagged");
        assert_eq!(issues[0].action, "swipe");
        assert_eq!(issues[0].step_index, 0);
        assert_eq!(issues[0].block_name.as_deref(), Some("first"));
    }

    // 16. lint_within_no_op ignores `within` on a scroll step (it's consumed)
    #[test]
    fn lint_within_ignores_scroll_step() {
        let toml_str = r#"
[flow]
name = "scroll within"

[[block]]

[[block.steps]]
action = "scroll"
within = { text = "Container" }
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_within_no_op(&flow);
        assert!(
            issues.is_empty(),
            "scroll consumes within, SHALL not be flagged: {issues:?}"
        );
    }

    // 17. lint_within_no_op ignores `within` when auto_scroll = true
    #[test]
    fn lint_within_ignores_auto_scroll_step() {
        let toml_str = r#"
[flow]
name = "auto scroll within"

[[block]]

[[block.steps]]
action = "tap"
auto_scroll = true
within = { text = "Container" }
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_within_no_op(&flow);
        assert!(
            issues.is_empty(),
            "auto_scroll consumes within, SHALL not be flagged: {issues:?}"
        );
    }

    // 18. lint_within_no_op skips steps without a within at all
    #[test]
    fn lint_within_skips_steps_without_within() {
        let toml_str = r#"
[flow]
name = "no within"

[[block]]

[[block.steps]]
action = "tap"
text = "OK"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_within_no_op(&flow);
        assert!(issues.is_empty(), "no within means no issue: {issues:?}");
    }

    // 19. lint_push_notification_phys: only an explicit `hardware = "virtual"`
    //     is quiet — absent hardware accepts either shape, so it is flagged.
    #[test]
    fn lint_push_notif_explicit_virtual_is_the_only_quiet_shape() {
        let toml_str = r#"
[flow]
name = "virtual only"

[[flow.apps]]
name = "myapp"
bundle = "com.example.app"

[[flow.apps.devices]]
os = "android"
hardware = "virtual"

[[block]]

[[block.steps]]
action = "push_notification"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_push_notification_phys(&flow);
        assert!(
            issues.is_empty(),
            "an app pinned to virtual can never reach hardware: {issues:?}"
        );
    }

    // 19b. Absent `hardware` permits real since #30, so the action that
    //      cannot run on hardware must warn there too.
    #[test]
    fn lint_push_notif_absent_hardware_is_flagged() {
        let toml_str = r#"
[flow]
name = "unspecified shape"

[[flow.apps]]
name = "myapp"
bundle = "com.example.app"

[[flow.apps.devices]]
os = "android"

[[block]]

[[block.steps]]
action = "push_notification"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_push_notification_phys(&flow);
        assert_eq!(
            issues.len(),
            1,
            "saying nothing about `hardware` SHALL be treated as permitting \
             real, not as pinning virtual: {issues:?}"
        );
        assert_eq!(issues[0].app_name, "myapp");
    }

    // 19c. An app with no `[[flow.apps.devices]]` block at all is unspecified
    //      by the same reasoning, and reaches the same default.
    #[test]
    fn lint_push_notif_no_devices_block_is_flagged() {
        let toml_str = r#"
[flow]
name = "no devices block"

[[flow.apps]]
name = "myapp"
bundle = "com.example.app"

[[block]]

[[block.steps]]
action = "push_notification"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_push_notification_phys(&flow);
        assert_eq!(
            issues.len(),
            1,
            "an app with no devices block runs on whatever is booted, phones \
             included: {issues:?}"
        );
        assert_eq!(issues[0].app_name, "myapp");
    }

    // 20. lint_push_notification_phys: app opts into real hardware AND uses the
    //     action => flagged, resolving target via flow-default first app
    #[test]
    fn lint_push_notif_real_hardware_default_app() {
        let toml_str = r#"
[flow]
name = "phys push"

[[flow.apps]]
name = "myapp"
bundle = "com.example.app"

[[flow.apps.devices]]
os = "android"
hardware = "real"

[[block]]
name = "notify"

[[block.steps]]
action = "push_notification"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_push_notification_phys(&flow);
        assert_eq!(issues.len(), 1, "real-hardware push SHALL be flagged");
        assert_eq!(issues[0].app_name, "myapp");
        assert_eq!(issues[0].step_index, 0);
        assert_eq!(issues[0].block_name.as_deref(), Some("notify"));
    }

    // 21. lint_push_notification_phys: array form ["virtual", "real"] also
    //     counts as phys-capable
    #[test]
    fn lint_push_notif_array_hardware_includes_real() {
        let toml_str = r#"
[flow]
name = "phys push array"

[[flow.apps]]
name = "myapp"
bundle = "com.example.app"

[[flow.apps.devices]]
os = "android"
hardware = ["virtual", "real"]

[[block]]

[[block.steps]]
action = "push_notification"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_push_notification_phys(&flow);
        assert_eq!(issues.len(), 1, "array including real SHALL be flagged");
        assert_eq!(issues[0].app_name, "myapp");
    }

    // 22. lint_push_notification_phys: step.app override targets a non-phys app =>
    //     not flagged even though another app is phys-capable
    #[test]
    fn lint_push_notif_step_app_override_to_virtual() {
        let toml_str = r#"
[flow]
name = "override target"

[[flow.apps]]
name = "physapp"
bundle = "com.example.phys"

[[flow.apps.devices]]
os = "android"
hardware = "real"

[[flow.apps]]
name = "virtualapp"
bundle = "com.example.virtual"

[[flow.apps.devices]]
os = "android"
hardware = "virtual"

[[block]]

[[block.steps]]
action = "push_notification"
app = "virtualapp"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_push_notification_phys(&flow);
        assert!(
            issues.is_empty(),
            "push targeting virtual app SHALL not be flagged: {issues:?}"
        );
    }

    // 24. max_concurrency = 0 is rejected (would deadlock the executor)
    #[test]
    fn zero_max_concurrency_rejected() {
        let toml_str = r#"
[flow]
name = "zero concurrency"

[flow.options]
max_concurrency = 0
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        let kinds: Vec<&ValidationErrorKind> = errors.iter().map(|e| &e.kind).collect();
        assert!(
            kinds.contains(&&ValidationErrorKind::InvalidConcurrency),
            "max_concurrency = 0 SHALL be rejected, got: {kinds:?}"
        );
    }

    // 25. suite_concurrency = 0 is rejected (would deadlock the executor)
    #[test]
    fn zero_suite_concurrency_rejected() {
        let toml_str = r#"
[flow]
name = "zero suite concurrency"

[flow.options]
suite_concurrency = 0
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        let kinds: Vec<&ValidationErrorKind> = errors.iter().map(|e| &e.kind).collect();
        assert!(
            kinds.contains(&&ValidationErrorKind::InvalidConcurrency),
            "suite_concurrency = 0 SHALL be rejected, got: {kinds:?}"
        );
    }

    // 26. Concurrency options >= 1 are accepted (no InvalidConcurrency)
    #[test]
    fn positive_concurrency_accepted() {
        let toml_str = r#"
[flow]
name = "valid concurrency"

[flow.options]
max_concurrency = 1
suite_concurrency = 4
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let errors = validate_flow(&flow);
        let kinds: Vec<&ValidationErrorKind> = errors.iter().map(|e| &e.kind).collect();
        assert!(
            !kinds.contains(&&ValidationErrorKind::InvalidConcurrency),
            "concurrency >= 1 SHALL be accepted, got: {kinds:?}"
        );
    }

    // 23. lint_push_notification_phys: non-push steps are ignored even when the
    //     app is phys-capable
    #[test]
    fn lint_push_notif_ignores_non_push_steps() {
        let toml_str = r#"
[flow]
name = "no push action"

[[flow.apps]]
name = "myapp"
bundle = "com.example.app"

[[flow.apps.devices]]
os = "android"
hardware = "real"

[[block]]

[[block.steps]]
action = "tap"
text = "OK"
"#;
        let flow = parse_flow(toml_str).expect("should parse");
        let issues = lint_push_notification_phys(&flow);
        assert!(
            issues.is_empty(),
            "no push_notification step SHALL produce no issues: {issues:?}"
        );
    }

    // ---------------------------------------------------------------
    // lint_unknown_step_fields — typos that serde swept into `params`
    // ---------------------------------------------------------------

    fn lint_keys(step_body: &str) -> Vec<(String, Option<String>)> {
        let toml_str = format!(
            "[flow]\nname = \"t\"\n\n[[block]]\nname = \"b\"\n\n[[block.steps]]\n{step_body}\n"
        );
        let flow = parse_flow(&toml_str).expect("fixture SHALL parse");
        lint_unknown_step_fields(&flow)
            .into_iter()
            .map(|i| (i.key, i.suggestion))
            .collect()
    }

    #[test]
    fn lint_flags_a_misspelled_flat_selector() {
        assert_eq!(
            lint_keys("action = \"tap\"\non_tex = \"Save\""),
            vec![("on_tex".to_string(), Some("on_text".to_string()))]
        );
    }

    #[test]
    fn lint_flags_a_misspelled_modifier_beside_a_working_selector() {
        // The quiet one: the step still resolves, against every "Save" on
        // screen instead of the second.
        assert_eq!(
            lint_keys("action = \"tap\"\non_text = \"Save\"\non_indx = 2"),
            vec![("on_indx".to_string(), Some("on_index".to_string()))]
        );
    }

    #[test]
    fn lint_flags_an_on_prefixed_key_that_resembles_nothing() {
        // No suggestion to offer, but `on_` is golem's prefix, so it is
        // still a typo and not somebody's action parameter.
        assert_eq!(
            lint_keys("action = \"tap\"\non_wibble = \"Save\""),
            vec![("on_wibble".to_string(), None)]
        );
    }

    #[test]
    fn lint_flags_a_misspelled_non_selector_field() {
        assert_eq!(
            lint_keys("action = \"type\"\ninpu = \"hello\""),
            vec![("inpu".to_string(), Some("input".to_string()))]
        );
    }

    #[test]
    fn lint_leaves_real_action_parameters_alone() {
        // Every key an action actually consumes, plus the ones mixin
        // expansion injects. A warning on any of these fires on a correct
        // flow, which is worse than the typo it is looking for.
        for key in [
            "url",
            "recipient",
            "body",
            "headers",
            "extract",
            "session",
            "count",
            "direction",
            "label",
            "message",
            "path",
            "payload",
            "permissions",
            "vars",
            "x",
            "y",
            "args",
            "script",
            "run",
            "fixture",
            "inbox",
            "provider",
            "subject",
            "title",
            "button",
            "buttons",
            "enabled",
            "latitude",
            "longitude",
            "as",
            "mixin",
        ] {
            let found = lint_keys(&format!("action = \"tap\"\n{key} = \"v\""));
            assert!(
                found.is_empty(),
                "`{key}` is a real parameter and SHALL NOT be flagged, got {found:?}"
            );
        }
    }

    #[test]
    fn a_correct_flat_selector_never_reaches_the_lint() {
        // Why the `on_` rule needs no exemption list: serde binds the real
        // ones to named fields, so only a misspelling can reach `params`.
        let flow = parse_flow(
            "[flow]\nname = \"t\"\n\n[[block]]\nname = \"b\"\n\n[[block.steps]]\n\
             action = \"tap\"\non_text = \"Save\"\non_index = 2\non_enabled = true\n",
        )
        .expect("fixture SHALL parse");
        assert!(
            flow.block[0].steps[0].params.is_empty(),
            "spelled-correctly selectors SHALL be fields, not params: {:?}",
            flow.block[0].steps[0].params
        );
        assert!(lint_unknown_step_fields(&flow).is_empty());
    }

    #[test]
    fn lint_stays_quiet_when_two_fields_are_equally_close() {
        // `tn` is one substitution from both `to` and `on`. Naming one of
        // them would be a coin flip, and warning without a name would be
        // noise on a key that may well be a parameter — so say nothing.
        assert!(
            lint_keys("action = \"tap\"\ntn = \"X\"").is_empty(),
            "an ambiguous near-miss SHALL NOT be guessed at"
        );
    }

    #[test]
    fn within_one_edit_is_bounded_at_one() {
        assert!(within_one_edit("on_text", "on_tex")); // deletion
        assert!(within_one_edit("on_index", "on_indx")); // substitution + shift
        assert!(within_one_edit("input", "inputs")); // insertion
        assert!(within_one_edit("scale", "scale")); // identical
        assert!(!within_one_edit("on_text", "on_txet")); // two substitutions
        assert!(!within_one_edit("app", "as"));
        assert!(!within_one_edit("on", "to"));
        assert!(!within_one_edit("points", "path"));
    }
}
