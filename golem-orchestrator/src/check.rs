//! `golem check`: the half of `golem run` that needs no device. It loads
//! golem.toml, then for each flow does what `plan` does before device work:
//! parse, merge, resolve the profile, expand mixins, validate, check the
//! `run_flow` subflows, and collect the lints. It calls the same functions
//! as `plan`, so the two can't disagree about a flow.

use std::path::{Path, PathBuf};

use crate::plan::{flow_errors, lint_warnings_for, parse_one, subflow_problems, FlowProblem};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    pub problem: FlowProblem,
}

#[derive(Debug, Default)]
pub struct CheckReport {
    /// The flows checked, in order.
    pub flows: Vec<PathBuf>,
    /// Each problem once, in the order found.
    pub findings: Vec<Finding>,
}

impl CheckReport {
    pub fn errors(&self) -> usize {
        self.count(Severity::Error)
    }

    pub fn warnings(&self) -> usize {
        self.count(Severity::Warning)
    }

    fn count(&self, severity: Severity) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == severity)
            .count()
    }

    fn push(&mut self, severity: Severity, problem: FlowProblem) {
        let finding = Finding { severity, problem };
        // A subflow or mixin shared by several flows is reported once.
        if !self.findings.contains(&finding) {
            self.findings.push(finding);
        }
    }

    fn warn(&mut self, file: &Path, lint: String) {
        // Lints are written for `run`'s output, which starts each one with
        // the file; here the file is a field of its own.
        let prefix = format!("{}:", file.display());
        let message = lint.strip_prefix(&prefix).unwrap_or(&lint).to_string();
        self.push(Severity::Warning, FlowProblem::new(file, message));
    }
}

/// Check `flows` as `golem run` would before any device work, with the
/// project at `project_root` and `active_profile`. Unlike `plan`, an error
/// in golem.toml is reported, and stops the check: every flow is merged
/// with it.
pub fn check_flows(
    flows: &[PathBuf],
    project_root: &Path,
    active_profile: Option<&str>,
) -> CheckReport {
    let mut report = CheckReport::default();
    let config_path = golem_parser::config::find_project_config(project_root)
        .unwrap_or_else(|| project_root.join("golem.toml"));
    // golem.toml is read by two parsers: `[[apps]]` here, and the defaults
    // (vars, options, teardown) below. `plan` tolerates either failing, as
    // `run` has already reported the first.
    let project = match crate::project::ProjectConfig::load_from(project_root) {
        Ok((project, _)) => project,
        Err(e) => {
            report.push(
                Severity::Error,
                FlowProblem::from_load_error(&config_path, &e),
            );
            return report;
        }
    };
    let defaults = match golem_parser::config::load_project_config(project_root) {
        Ok(defaults) => defaults,
        Err(e) => {
            report.push(
                Severity::Error,
                FlowProblem::from_load_error(&config_path, &e),
            );
            return report;
        }
    };

    for path in flows {
        report.flows.push(path.clone());
        let (flow, notes) = match parse_one(
            path,
            &project.apps,
            defaults.as_ref(),
            project_root,
            active_profile,
        ) {
            Ok(parsed) => parsed,
            Err(e) => {
                report.push(Severity::Error, FlowProblem::from_load_error(path, &e));
                continue;
            }
        };
        for message in flow_errors(&flow, path) {
            report.push(Severity::Error, FlowProblem::new(path, message));
        }
        let subflows = subflow_problems(&flow, path);
        for problem in subflows.errors {
            report.push(Severity::Error, problem);
        }
        for lint in notes.into_iter().chain(lint_warnings_for(path, &flow)) {
            report.warn(path, lint);
        }
        for (file, lint) in subflows.warnings {
            report.warn(&file, lint);
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN: &str = r#"
[flow]
name = "clean"

[[block]]
name = "main"
steps = [{ action = "hide_keyboard" }]
"#;

    fn write(dir: &Path, rel: &str, text: &str) -> PathBuf {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
        std::fs::write(&path, text).expect("write");
        path
    }

    fn calling(child: &str) -> String {
        format!(
            r#"
[flow]
name = "parent"

[[block]]
name = "child"
run_flow = "{child}"
"#
        )
    }

    fn errors(report: &CheckReport) -> Vec<&FlowProblem> {
        report
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .map(|f| &f.problem)
            .collect()
    }

    fn ends_with(file: &Path, name: &str) -> bool {
        file.to_string_lossy().ends_with(name)
    }

    #[test]
    fn a_clean_flow_has_no_findings() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let flow = write(tmp.path(), "a.test.toml", CLEAN);
        let report = check_flows(std::slice::from_ref(&flow), tmp.path(), None);
        assert_eq!(report.flows, vec![flow]);
        assert!(report.findings.is_empty(), "{:?}", report.findings);
    }

    #[test]
    fn a_toml_syntax_error_has_its_line_and_column() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let flow = write(
            tmp.path(),
            "a.test.toml",
            "[flow]\nname = \"a\"\nsteps = [\n",
        );
        let report = check_flows(std::slice::from_ref(&flow), tmp.path(), None);
        let errs = errors(&report);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(errs[0].file, flow);
        assert_eq!(errs[0].line, Some(4), "{errs:?}");
        assert_eq!(errs[0].column, Some(1), "{errs:?}");
    }

    #[test]
    fn a_validation_error_names_the_flow() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let flow = write(
            tmp.path(),
            "a.test.toml",
            &CLEAN.replace("name = \"main\"", "name = \"main\"\nnext = \"nowhere\""),
        );
        let report = check_flows(std::slice::from_ref(&flow), tmp.path(), None);
        let errs = errors(&report);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(errs[0].file, flow);
        assert!(errs[0].message.contains("nowhere"), "{errs:?}");
    }

    #[test]
    fn a_broken_subflow_is_reported_in_the_subflow() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let child = write(tmp.path(), "sub/child.test.toml", "[flow\n");
        let flow = write(tmp.path(), "a.test.toml", &calling("sub/child.test.toml"));
        let report = check_flows(&[flow], tmp.path(), None);
        let errs = errors(&report);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(errs[0].file, child);
        assert_eq!(errs[0].line, Some(1), "{errs:?}");
    }

    #[test]
    fn a_subflow_of_a_subflow_is_validated() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let grandchild = write(
            tmp.path(),
            "c.test.toml",
            &CLEAN.replace("name = \"main\"", "name = \"main\"\nnext = \"nowhere\""),
        );
        write(tmp.path(), "b.test.toml", &calling("c.test.toml"));
        let flow = write(tmp.path(), "a.test.toml", &calling("b.test.toml"));
        let report = check_flows(&[flow], tmp.path(), None);
        let errs = errors(&report);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(errs[0].file, grandchild);
    }

    #[test]
    fn subflows_that_call_each_other_are_checked_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write(tmp.path(), "b.test.toml", &calling("a.test.toml"));
        let flow = write(tmp.path(), "a.test.toml", &calling("b.test.toml"));
        let report = check_flows(&[flow], tmp.path(), None);
        assert!(report.findings.is_empty(), "{:?}", report.findings);
    }

    #[test]
    fn a_subflow_shared_by_two_flows_is_reported_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write(tmp.path(), "shared.test.toml", "[flow\n");
        let a = write(tmp.path(), "a.test.toml", &calling("shared.test.toml"));
        let b = write(tmp.path(), "b.test.toml", &calling("shared.test.toml"));
        let report = check_flows(&[a, b], tmp.path(), None);
        assert_eq!(report.errors(), 1, "{:?}", report.findings);
    }

    #[test]
    fn a_broken_mixin_is_reported_in_the_mixin() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write(tmp.path(), "__mixins__/m.toml", "steps = [\n");
        let flow = write(
            tmp.path(),
            "a.test.toml",
            &CLEAN.replace(
                "{ action = \"hide_keyboard\" }",
                "{ action = \"load_mixin\", mixin = \"m\" }",
            ),
        );
        let report = check_flows(&[flow], tmp.path(), None);
        let errs = errors(&report);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(ends_with(&errs[0].file, "__mixins__/m.toml"), "{errs:?}");
        assert_eq!(errs[0].line, Some(2), "{errs:?}");
    }

    #[test]
    fn a_broken_golem_toml_stops_the_check() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = write(tmp.path(), "golem.toml", "[[apps]\n");
        let flow = write(tmp.path(), "a.test.toml", CLEAN);
        let report = check_flows(&[flow], tmp.path(), None);
        let errs = errors(&report);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(ends_with(&errs[0].file, "golem.toml"), "{errs:?}");
        assert_eq!(errs[0].file.file_name(), config.file_name());
        assert!(report.flows.is_empty(), "no flow SHALL be checked");
    }

    #[test]
    fn a_lint_is_a_warning_without_the_file_in_its_message() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let flow = write(
            tmp.path(),
            "a.test.toml",
            &CLEAN.replace("name = \"clean\"", "name = \"clean\"\nseed = 1"),
        );
        let report = check_flows(std::slice::from_ref(&flow), tmp.path(), None);
        assert_eq!(report.errors(), 0, "{:?}", report.findings);
        assert_eq!(report.warnings(), 1, "{:?}", report.findings);
        let warning = &report.findings[0].problem;
        assert_eq!(warning.file, flow);
        assert!(warning.message.contains("seed"), "{warning:?}");
        assert!(
            !warning.message.contains(&*flow.to_string_lossy()),
            "{warning:?}"
        );
    }
}
