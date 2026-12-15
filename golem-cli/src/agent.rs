//! Whether a coding agent runs golem, read from the variables agents set in
//! the shells they run commands in. `golem run` then defaults to toon.
//!
//! Whether stdout is a terminal does not decide it: several agents run
//! commands in a pty or an IDE terminal. Only markers that a terminal a
//! person types in never has are listed, so a person never gets toon by
//! accident; an agent that sets none keeps the human view.

/// Generic markers: an agent's name, or a truthy value. Read first, as the
/// cross-agent convention.
const GENERIC_MARKERS: &[&str] = &["AI_AGENT", "AGENT"];

/// Markers one agent sets, any non-empty value.
///
/// Deliberately not here, because a terminal a person types in can have
/// them: `CLAUDECODE` (Claude Code's IDE extensions set it in integrated
/// terminals), `CLINE_ACTIVE` and `ROO_ACTIVE` (on named terminals a person
/// can use), `CURSOR_TRACE_ID`, `TERM_PROGRAM`, `VSCODE_*` and `ZED_TERM`
/// (every terminal of that editor), `REPL_ID` (all of Replit), `CI`, and
/// `PAGER` heuristics.
const AGENT_MARKERS: &[&str] = &[
    "CLAUDE_CODE_CHILD_SESSION",
    "CODEX_THREAD_ID",
    "CODEX_CI",
    "CODEX_SANDBOX",
    "GEMINI_CLI",
    "QWEN_CODE",
    "COPILOT_AGENT",
    "COPILOT_CLI",
    "OPENCODE",
    "GOOSE_TERMINAL",
    "CURSOR_AGENT",
    "PI_CODING_AGENT",
    "CRUSH",
    "AGENT_CONTEXT_OUT",
];

/// Every variable [`marker`] reads.
pub fn marker_names() -> impl Iterator<Item = &'static str> {
    GENERIC_MARKERS.iter().chain(AGENT_MARKERS).copied()
}

/// The first agent marker set, by `env`'s lookup. A generic marker set to
/// `0`, `false`, `no` or `off` (any case) says no agent.
pub fn marker(env: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    let set = |name: &str| env(name).is_some_and(|v| !v.trim().is_empty());
    for &name in GENERIC_MARKERS {
        if let Some(value) = env(name) {
            let value = value.trim().to_ascii_lowercase();
            if !value.is_empty() && !matches!(value.as_str(), "0" | "false" | "no" | "off") {
                return Some(name);
            }
        }
    }
    AGENT_MARKERS.iter().copied().find(|name| set(name))
}

/// The `golem run` output formats: `explicit` when `--output` was given,
/// else toon under an agent and human otherwise. With toon picked for an
/// agent, also the line that says so.
pub fn run_outputs(explicit: &[String], marker: Option<&str>) -> (Vec<String>, Option<String>) {
    if !explicit.is_empty() {
        return (explicit.to_vec(), None);
    }
    match marker {
        Some(name) => (
            vec!["toon".to_string()],
            Some(format!(
                "output: toon ({name} is set); --output human for the console view"
            )),
        ),
        None => (vec!["human".to_string()], None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn no_marker_is_no_agent() {
        assert_eq!(marker(env(&[])), None);
    }

    #[test]
    fn every_listed_marker_is_an_agent() {
        for &name in GENERIC_MARKERS.iter().chain(AGENT_MARKERS) {
            assert_eq!(marker(env(&[(name, "1")])), Some(name), "{name}");
        }
        assert_eq!(
            marker(env(&[("AI_AGENT", "claude-code_2-1-301_agent")])),
            Some("AI_AGENT"),
            "any value names an agent, a version string included"
        );
    }

    #[test]
    fn a_falsy_or_empty_generic_marker_is_no_agent() {
        for value in ["0", "false", "FALSE", "No", "off", "", "  "] {
            assert_eq!(
                marker(env(&[("AI_AGENT", value)])),
                None,
                "AI_AGENT={value:?}"
            );
            assert_eq!(marker(env(&[("AGENT", value)])), None, "AGENT={value:?}");
        }
    }

    #[test]
    fn an_empty_agent_marker_is_no_agent() {
        assert_eq!(marker(env(&[("GEMINI_CLI", "")])), None);
    }

    #[test]
    fn what_a_persons_terminal_can_have_is_no_agent() {
        for name in [
            "CLAUDECODE",
            "CLINE_ACTIVE",
            "ROO_ACTIVE",
            "CURSOR_TRACE_ID",
            "TERM_PROGRAM",
            "VSCODE_PID",
            "ZED_TERM",
            "REPL_ID",
            "CI",
            "PAGER",
            "GIT_PAGER",
        ] {
            assert_eq!(marker(env(&[(name, "1")])), None, "{name}");
        }
    }

    #[test]
    fn the_generic_marker_is_named_first() {
        assert_eq!(
            marker(env(&[("CODEX_CI", "1"), ("AI_AGENT", "codex")])),
            Some("AI_AGENT")
        );
    }

    #[test]
    fn an_agent_gets_toon_and_is_told_why() {
        let (outputs, note) = run_outputs(&[], Some("AI_AGENT"));
        assert_eq!(outputs, ["toon"]);
        assert_eq!(
            note.as_deref(),
            Some("output: toon (AI_AGENT is set); --output human for the console view")
        );
    }

    #[test]
    fn a_person_gets_human_and_no_note() {
        assert_eq!(run_outputs(&[], None), (vec!["human".to_string()], None));
    }

    #[test]
    fn output_wins_over_a_marker() {
        let explicit = vec!["human".to_string()];
        assert_eq!(
            run_outputs(&explicit, Some("AI_AGENT")),
            (explicit.clone(), None)
        );
        let json = vec!["json".to_string(), "junit".to_string()];
        assert_eq!(run_outputs(&json, None), (json.clone(), None));
    }
}
