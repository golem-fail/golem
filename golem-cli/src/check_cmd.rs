#![allow(clippy::disallowed_macros)] // a command renderer: stdout is its output

//! `golem check`: select flows as `run` does, check them without a device,
//! and print the findings.

use std::path::{Path, PathBuf};

use golem_orchestrator::check::{check_flows, CheckReport, Finding, Severity};

use crate::cli::{CheckArgs, CheckOutput};
use crate::discovery::{self, TagFilter};

/// Exit code when the selection matches no flow file, so a mistyped path
/// or tag fails rather than passing a check of nothing.
pub const NO_FLOWS: i32 = 3;

pub fn run(args: &CheckArgs) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_root =
        golem_orchestrator::project::find_project_root(&cwd).unwrap_or_else(|| cwd.clone());
    let tag_filters: Vec<TagFilter> = args.tags.iter().map(|t| TagFilter::parse(t)).collect();

    let mut flows = Vec::new();
    let roots = if args.files.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        args.files.clone()
    };
    for root in &roots {
        if root.is_dir() {
            flows.extend(discovery::discover_flow_paths_for_check(
                root,
                &tag_filters,
            )?);
        } else {
            flows.push(root.clone());
        }
    }
    if flows.is_empty() {
        eprintln!("golem check: no flow files found");
        return Ok(NO_FLOWS);
    }

    let report = check_flows(&flows, &project_root, args.profile.as_deref());
    for output in &args.outputs {
        match output {
            CheckOutput::Human => eprint!("{}", human(&report, &cwd)),
            CheckOutput::Github => print!("{}", github(&report, &cwd)),
            CheckOutput::Json => println!("{}", json(&report, &cwd)),
        }
    }
    Ok(exit_code(&report, args.deny_warnings))
}

fn exit_code(report: &CheckReport, deny_warnings: bool) -> i32 {
    if report.errors() > 0 || (deny_warnings && report.warnings() > 0) {
        1
    } else {
        0
    }
}

/// `file` relative to `cwd` where it is under it, as GitHub places an
/// annotation by its path from the repository root.
fn shown(file: &Path, cwd: &Path) -> String {
    file.strip_prefix(cwd)
        .or_else(|_| file.strip_prefix("./"))
        .unwrap_or(file)
        .display()
        .to_string()
}

fn severity(f: &Finding) -> &'static str {
    match f.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    }
}

fn location(f: &Finding, cwd: &Path) -> String {
    let p = &f.problem;
    match (p.line, p.column) {
        (Some(line), Some(column)) => format!("{}:{line}:{column}", shown(&p.file, cwd)),
        _ => shown(&p.file, cwd),
    }
}

fn human(report: &CheckReport, cwd: &Path) -> String {
    let mut out = String::new();
    for f in &report.findings {
        out.push_str(&format!(
            "{}: {}: {}\n",
            location(f, cwd),
            severity(f),
            f.problem.message
        ));
    }
    let flows = report.flows.len();
    out.push_str(&format!(
        "checked {flows} flow{}: {} error{}, {} warning{}\n",
        plural(flows),
        report.errors(),
        plural(report.errors()),
        report.warnings(),
        plural(report.warnings()),
    ));
    out
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// GitHub Actions workflow commands, one per finding:
/// `::error file=…,line=…,col=…::message`.
fn github(report: &CheckReport, cwd: &Path) -> String {
    let mut out = String::new();
    for f in &report.findings {
        let p = &f.problem;
        let mut props = format!("file={}", escape_property(&shown(&p.file, cwd)));
        if let (Some(line), Some(column)) = (p.line, p.column) {
            props.push_str(&format!(",line={line},col={column}"));
        }
        out.push_str(&format!(
            "::{} {props}::{}\n",
            severity(f),
            escape_data(&p.message)
        ));
    }
    out
}

/// A workflow command's message: `%`, CR and LF are escaped.
fn escape_data(s: &str) -> String {
    s.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// A workflow command's property value: also `:` and `,`, which delimit
/// properties.
fn escape_property(s: &str) -> String {
    escape_data(s).replace(':', "%3A").replace(',', "%2C")
}

fn json(report: &CheckReport, cwd: &Path) -> serde_json::Value {
    serde_json::json!({
        "flows": report.flows.iter().map(|f| shown(f, cwd)).collect::<Vec<_>>(),
        "errors": report.errors(),
        "warnings": report.warnings(),
        "findings": report.findings.iter().map(|f| serde_json::json!({
            "severity": severity(f),
            "file": shown(&f.problem.file, cwd),
            "line": f.problem.line,
            "column": f.problem.column,
            "message": f.problem.message,
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use golem_orchestrator::plan::FlowProblem;

    fn report() -> CheckReport {
        let cwd = Path::new("/repo");
        CheckReport {
            flows: vec![cwd.join("e2e/a.test.toml"), cwd.join("e2e/b.test.toml")],
            findings: vec![
                Finding {
                    severity: Severity::Error,
                    problem: FlowProblem {
                        file: cwd.join("e2e/a.test.toml"),
                        line: Some(3),
                        column: Some(7),
                        message: "expected `]`".into(),
                    },
                },
                Finding {
                    severity: Severity::Warning,
                    problem: FlowProblem::new(
                        &cwd.join("e2e/b.test.toml"),
                        "50% done,\nnext: line",
                    ),
                },
            ],
        }
    }

    #[test]
    fn human_lines_lead_with_the_location() {
        assert_eq!(
            human(&report(), Path::new("/repo")),
            "e2e/a.test.toml:3:7: error: expected `]`\n\
             e2e/b.test.toml: warning: 50% done,\nnext: line\n\
             checked 2 flows: 1 error, 1 warning\n"
        );
    }

    #[test]
    fn github_annotations_place_and_escape_each_finding() {
        assert_eq!(
            github(&report(), Path::new("/repo")),
            "::error file=e2e/a.test.toml,line=3,col=7::expected `]`\n\
             ::warning file=e2e/b.test.toml::50%25 done,%0Anext: line\n"
        );
    }

    #[test]
    fn a_property_escapes_its_delimiters() {
        assert_eq!(escape_property("a:b,c%"), "a%3Ab%2Cc%25");
    }

    #[test]
    fn json_lists_flows_counts_and_findings() {
        let v = json(&report(), Path::new("/repo"));
        assert_eq!(v["flows"][1], "e2e/b.test.toml");
        assert_eq!(v["errors"], 1);
        assert_eq!(v["warnings"], 1);
        assert_eq!(v["findings"][0]["severity"], "error");
        assert_eq!(v["findings"][0]["line"], 3);
        assert_eq!(v["findings"][0]["column"], 7);
        assert_eq!(v["findings"][1]["line"], serde_json::Value::Null);
    }

    /// This repo's own flows SHALL check clean, so `cargo t` catches a
    /// broken one as CI's `golem check e2e/` does.
    #[test]
    fn the_e2e_flows_check_clean() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("golem-cli has a parent directory");
        let flows = discovery::discover_flow_paths_for_check(&repo.join("e2e"), &[])
            .expect("e2e/ SHALL be readable");
        assert!(!flows.is_empty(), "e2e/ SHALL hold flows");
        let report = check_flows(&flows, repo, None);
        assert!(report.findings.is_empty(), "{}", human(&report, repo));
    }

    #[test]
    fn warnings_fail_only_with_deny_warnings() {
        let mut r = report();
        r.findings.remove(0);
        assert_eq!(exit_code(&r, false), 0);
        assert_eq!(exit_code(&r, true), 1);
        assert_eq!(exit_code(&report(), false), 1);
    }
}
