//! The `golem run` command that repeats one failed flow: its file, the
//! device it ran on, its seed, and the flags that changed what it did.

use std::path::Path;

use crate::{FlowReport, SuiteReport};

/// What a rerun needs beyond the flow's own report.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RerunContext {
    /// The original run's flags that change what a flow does (`--var`,
    /// `--profile`, `--a11y`, …), already split into arguments.
    pub args: Vec<String>,
    /// The directory the original run was started from. A flow path
    /// under it is printed relative to it.
    pub cwd: Option<String>,
}

/// Set `rerun_command` on every failed flow that knows its file.
pub fn fill_rerun_commands(report: &mut SuiteReport, ctx: &RerunContext) {
    for flow in &mut report.flows {
        flow.rerun_command = rerun_command(flow, ctx);
    }
}

/// The command, or `None` for a flow that passed or whose file is unknown.
pub fn rerun_command(flow: &FlowReport, ctx: &RerunContext) -> Option<String> {
    if !flow.is_failed() {
        return None;
    }
    let path = flow.flow_path.as_deref()?;
    let mut args: Vec<String> = vec!["golem".into(), "run".into(), display_path(path, ctx)];
    // `device_name` is the event stream's device id, `{platform}/{name}`.
    if let Some((platform, name)) = flow.device_name.as_deref().and_then(|d| d.split_once('/')) {
        match flow.os_major {
            // `--os` names the platform too, and pins the version a
            // same-named simulator on another runtime would not have.
            Some(major) if major > 0 => args.extend(["--os".into(), format!("{platform}:{major}")]),
            _ => args.extend(["--platform".into(), platform.to_string()]),
        }
        args.extend(["--device".into(), name.to_string()]);
    }
    if let Some(seed) = flow.seed {
        args.extend(["--seed".into(), seed.to_string()]);
    }
    args.extend(ctx.args.iter().cloned());
    Some(
        args.iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn display_path(path: &str, ctx: &RerunContext) -> String {
    ctx.cwd
        .as_deref()
        .and_then(|cwd| Path::new(path).strip_prefix(cwd).ok())
        .map(|rel| rel.display().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// Quote `arg` for a POSIX shell when it holds anything but plainly
/// safe characters.
pub fn shell_quote(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(path: &str, device: &str, os_major: u32, seed: u64) -> FlowReport {
        FlowReport {
            flow_name: "login".into(),
            success: false,
            flow_path: Some(path.into()),
            device_name: Some(device.into()),
            os_major: Some(os_major),
            seed: Some(seed),
            ..FlowReport::default()
        }
    }

    fn ctx(args: &[&str], cwd: Option<&str>) -> RerunContext {
        RerunContext {
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: cwd.map(str::to_string),
        }
    }

    #[test]
    fn a_failed_flow_reruns_on_its_device_with_its_seed() {
        let flow = failed("/p/e2e/login.test.toml", "ios/iPhone 17", 26, 42);
        assert_eq!(
            rerun_command(&flow, &ctx(&[], Some("/p"))).as_deref(),
            Some("golem run e2e/login.test.toml --os ios:26 --device 'iPhone 17' --seed 42")
        );
    }

    #[test]
    fn a_passed_flow_has_no_rerun() {
        let flow = FlowReport {
            success: true,
            ..failed("/p/a.test.toml", "android/Pixel_7a", 35, 1)
        };
        assert_eq!(rerun_command(&flow, &ctx(&[], None)), None);
    }

    #[test]
    fn a_flow_without_its_file_has_no_rerun() {
        let flow = FlowReport {
            flow_path: None,
            ..failed("/p/a.test.toml", "android/Pixel_7a", 35, 1)
        };
        assert_eq!(rerun_command(&flow, &ctx(&[], None)), None);
    }

    #[test]
    fn the_run_s_own_flags_follow_and_are_quoted() {
        let flow = failed("/p/a.test.toml", "android/Pixel_7a", 35, 7);
        let cmd = rerun_command(
            &flow,
            &ctx(
                &["--var", "GREETING=it's here", "--profile", "staging"],
                Some("/p"),
            ),
        )
        .expect("a command");
        assert_eq!(
            cmd,
            r"golem run a.test.toml --os android:35 --device Pixel_7a --seed 7 --var 'GREETING=it'\''s here' --profile staging"
        );
    }

    #[test]
    fn a_path_outside_the_run_s_directory_stays_absolute() {
        let flow = failed("/elsewhere/a.test.toml", "android/Pixel_7a", 35, 7);
        let cmd = rerun_command(&flow, &ctx(&[], Some("/p"))).expect("a command");
        assert!(
            cmd.starts_with("golem run /elsewhere/a.test.toml "),
            "{cmd}"
        );
    }

    #[test]
    fn a_flow_that_never_reached_a_device_reruns_by_file_alone() {
        let flow = FlowReport {
            device_name: None,
            seed: None,
            os_major: None,
            ..failed("/p/broken.test.toml", "", 0, 0)
        };
        assert_eq!(
            rerun_command(&flow, &ctx(&[], Some("/p"))).as_deref(),
            Some("golem run broken.test.toml")
        );
    }

    #[test]
    fn an_unknown_os_version_falls_back_to_the_platform() {
        let flow = FlowReport {
            os_major: None,
            ..failed("/p/a.test.toml", "ios/iPhone 17", 0, 3)
        };
        let cmd = rerun_command(&flow, &ctx(&[], Some("/p"))).expect("a command");
        assert!(cmd.contains("--platform ios --device 'iPhone 17'"), "{cmd}");
    }

    #[test]
    fn every_failed_flow_gets_its_own_command() {
        let mut report = SuiteReport {
            flows: vec![
                failed("/p/a.test.toml", "ios/iPhone 17", 26, 1),
                FlowReport {
                    success: true,
                    ..failed("/p/b.test.toml", "ios/iPhone 17", 26, 2)
                },
                failed("/p/c.test.toml", "android/Pixel_7a", 35, 3),
            ],
            ..SuiteReport::default()
        };
        fill_rerun_commands(&mut report, &ctx(&[], Some("/p")));
        let cmds: Vec<_> = report
            .flows
            .iter()
            .map(|f| f.rerun_command.as_deref())
            .collect();
        assert_eq!(
            cmds,
            vec![
                Some("golem run a.test.toml --os ios:26 --device 'iPhone 17' --seed 1"),
                None,
                Some("golem run c.test.toml --os android:35 --device Pixel_7a --seed 3"),
            ]
        );
    }
}
