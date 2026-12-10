//! The stamp golem writes into each install script it renders, and the
//! upgrade that keeps a project's config block.
//!
//! A rendered script has two parts. The lines between the `golem:config`
//! markers belong to the project. Everything else belongs to golem, and the
//! stamp line under the shebang names the template and hashes that part, so
//! golem can tell an untouched script from an edited one, and an untouched
//! one from one an older golem rendered.

use anyhow::{bail, Result};
use sha1::{Digest, Sha1};

use crate::scaffold::{render_install_script, InstallFramework};

pub const BLOCK_START: &str = "# >>> golem:config";
pub const BLOCK_END: &str = "# <<< golem:config";
const STAMP_PREFIX: &str = "# golem-install-script: ";

/// How a script on disk compares with this golem's template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stamp {
    /// golem's part is what this golem renders.
    Current(InstallFramework),
    /// golem's part is untouched, but an older (or newer) golem rendered it.
    Stale(InstallFramework),
    /// The stamp names a template, but golem's part was changed since.
    Edited(InstallFramework),
    /// golem's config markers but no stamp: the stamp line was removed, so
    /// the script counts as edited, from a template golem can't name.
    StampRemoved,
    /// Neither stamp nor markers: written by hand.
    Unstamped,
}

/// The script's lines with CRLF folded to LF.
fn lines(text: &str) -> Vec<&str> {
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

/// Index of the start and end marker lines, when each appears exactly once
/// and in that order.
fn block_bounds(lines: &[&str]) -> Option<(usize, usize)> {
    let starts: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i] == BLOCK_START)
        .collect();
    let ends: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i] == BLOCK_END)
        .collect();
    match (starts.as_slice(), ends.as_slice()) {
        ([s], [e]) if s < e => Some((*s, *e)),
        _ => None,
    }
}

/// golem's part: the script without its stamp line and without the lines
/// between the markers (the markers themselves stay).
fn golem_part(text: &str) -> String {
    let lines = lines(text);
    let bounds = block_bounds(&lines);
    lines
        .iter()
        .enumerate()
        .filter(|(i, l)| {
            !l.starts_with(STAMP_PREFIX) && !bounds.is_some_and(|(s, e)| *i > s && *i < e)
        })
        .map(|(_, l)| *l)
        .collect::<Vec<_>>()
        .join("\n")
}

fn digest(text: &str) -> String {
    let hash = Sha1::digest(golem_part(text).as_bytes());
    hash.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Add the stamp line under the shebang of a freshly rendered script.
pub fn stamp(rendered: &str, framework: InstallFramework) -> String {
    let line = format!("{STAMP_PREFIX}{} {}", framework.label(), digest(rendered));
    match rendered.split_once('\n') {
        Some((shebang, rest)) if shebang.starts_with("#!") => format!("{shebang}\n{line}\n{rest}"),
        _ => format!("{line}\n{rendered}"),
    }
}

/// The template and hash a script's stamp line records.
fn read_stamp(text: &str) -> Option<(InstallFramework, &str)> {
    let line = text
        .lines()
        .take(5)
        .find_map(|l| l.strip_prefix(STAMP_PREFIX))?;
    let (label, hash) = line.trim().split_once(' ')?;
    let framework = InstallFramework::ALL
        .into_iter()
        .find(|f| f.label() == label)?;
    Some((framework, hash.trim()))
}

/// The template the script's stamp names, if any.
pub fn framework_of(text: &str) -> Option<InstallFramework> {
    read_stamp(text).map(|(f, _)| f)
}

/// Compare a script with what this golem renders.
pub fn check(text: &str) -> Result<Stamp> {
    let Some((framework, hash)) = read_stamp(text) else {
        return Ok(if block_bounds(&lines(text)).is_some() {
            Stamp::StampRemoved
        } else {
            Stamp::Unstamped
        });
    };
    if digest(text) != hash {
        return Ok(Stamp::Edited(framework));
    }
    let fresh = render_install_script(framework, &[])?;
    Ok(if golem_part(&fresh) == golem_part(text) {
        Stamp::Current(framework)
    } else {
        Stamp::Stale(framework)
    })
}

/// A script rewritten from the current template.
#[derive(Debug)]
pub struct Upgrade {
    pub text: String,
    /// Settings golem's new part reads that its old part didn't.
    pub new_settings: Vec<String>,
}

/// Rewrite `old` from `framework`'s current template, keeping the lines
/// between its markers. Fails when `old` has no usable block: without one
/// there is nothing to keep, and the caller scaffolds afresh instead.
pub fn upgrade(old: &str, framework: InstallFramework) -> Result<Upgrade> {
    let old_lines = lines(old);
    let Some((s, e)) = block_bounds(&old_lines) else {
        bail!("no `{BLOCK_START}` … `{BLOCK_END}` block to keep");
    };
    let block = &old_lines[s + 1..e];

    let fresh = render_install_script(framework, &[])?;
    let fresh_lines = lines(&fresh);
    let Some((fs, fe)) = block_bounds(&fresh_lines) else {
        bail!("the {} template has no config block", framework.label());
    };
    let mut out: Vec<&str> = Vec::with_capacity(fresh_lines.len());
    out.extend_from_slice(&fresh_lines[..=fs]);
    out.extend_from_slice(block);
    out.extend_from_slice(&fresh_lines[fe..]);
    // `fresh` is already stamped; restamp for the spliced block (the hash
    // doesn't cover it, but keep one stamp line, not two).
    let unstamped: Vec<&str> = out
        .into_iter()
        .filter(|l| !l.starts_with(STAMP_PREFIX))
        .collect();
    let text = stamp(&unstamped.join("\n"), framework);

    let before = settings(&golem_part(old));
    let new_settings = settings(&golem_part(&text))
        .into_iter()
        .filter(|s| !before.contains(s))
        .collect();
    Ok(Upgrade { text, new_settings })
}

/// The environment settings golem's part reads: each `NAME` in a line that
/// starts `VAR="${NAME:-`.
fn settings(part: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in part.lines() {
        let Some((var, rest)) = line.split_once("=\"${") else {
            continue;
        };
        if var.is_empty() || !var.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
            continue;
        }
        let Some((name, _)) = rest.split_once(":-") else {
            continue;
        };
        if name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && !name.starts_with("GOLEM_")
            && !out.iter().any(|n| n == name)
        {
            out.push(name.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPO: &[(&str, &str)] = &[
        ("EXPO_DIR", "./mobile"),
        ("PM_RUNNER", "pnpm expo"),
        ("PM_INSTALL", "pnpm install"),
        ("IOS_SCHEME", ""),
    ];

    fn expo() -> String {
        render_install_script(InstallFramework::Expo, EXPO).expect("render")
    }

    #[test]
    fn every_template_renders_with_a_stamp_and_one_config_block() {
        for f in InstallFramework::ALL {
            let text = render_install_script(f, &[]).expect("render");
            assert_eq!(framework_of(&text), Some(f), "{} stamp", f.label());
            assert!(
                block_bounds(&lines(&text)).is_some(),
                "{} SHALL have one config block",
                f.label()
            );
            assert!(
                !golem_part(&text).contains("{{"),
                "{}: every placeholder SHALL sit inside the config block",
                f.label()
            );
            assert_eq!(check(&text).expect("check"), Stamp::Current(f));
        }
    }

    #[test]
    fn the_stamp_sits_under_the_shebang() {
        let text = expo();
        let mut l = text.lines();
        assert_eq!(l.next(), Some("#!/usr/bin/env bash"));
        assert!(l
            .next()
            .is_some_and(|s| s.starts_with("# golem-install-script: expo ")));
    }

    #[test]
    fn editing_the_config_block_keeps_the_script_current() {
        let text = expo().replace(
            "EXPO_DIR=\"./mobile\"",
            "EXPO_DIR=\"./apps/mobile\"\nexport FOO=bar",
        );
        assert_eq!(
            check(&text).expect("check"),
            Stamp::Current(InstallFramework::Expo)
        );
    }

    #[test]
    fn editing_outside_the_block_marks_the_script_edited() {
        let text = expo().replace("EAS_MATCH:-commit", "EAS_MATCH:-latest");
        assert_eq!(
            check(&text).expect("check"),
            Stamp::Edited(InstallFramework::Expo)
        );
    }

    #[test]
    fn crlf_line_endings_do_not_count_as_an_edit() {
        let text = expo().replace('\n', "\r\n");
        assert_eq!(
            check(&text).expect("check"),
            Stamp::Current(InstallFramework::Expo)
        );
    }

    #[test]
    fn a_script_whose_stamp_was_removed_counts_as_edited() {
        let text: String = expo()
            .lines()
            .filter(|l| !l.starts_with(STAMP_PREFIX))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(check(&text).expect("check"), Stamp::StampRemoved);
    }

    #[test]
    fn a_script_without_a_stamp_is_unstamped() {
        assert_eq!(
            check("#!/bin/sh\necho hi\n").expect("check"),
            Stamp::Unstamped
        );
    }

    /// An old golem's render: golem's part differs, and the stamp matches it.
    fn older_render() -> String {
        let current = expo();
        let old = current
            .replace("EAS_MATCH=\"${EAS_MATCH:-commit}\"\n", "")
            .replace("set -euo pipefail", "set -eu");
        let unstamped: Vec<&str> = old
            .lines()
            .filter(|l| !l.starts_with(STAMP_PREFIX))
            .collect();
        stamp(&(unstamped.join("\n") + "\n"), InstallFramework::Expo)
    }

    #[test]
    fn an_untouched_older_render_is_stale() {
        assert_eq!(
            check(&older_render()).expect("check"),
            Stamp::Stale(InstallFramework::Expo)
        );
    }

    #[test]
    fn upgrade_keeps_the_block_byte_for_byte_and_replaces_the_rest() {
        let old = older_render().replace(
            "EXPO_DIR=\"./mobile\"",
            "EXPO_DIR=\"./apps/mobile\"\nif [[ -n \"${CI:-}\" ]]; then export EXPO_BUILD_MODE=eas; fi",
        );
        let up = upgrade(&old, InstallFramework::Expo).expect("upgrade");

        let block = |t: &str| {
            let l = lines(t);
            let (s, e) = block_bounds(&l).expect("block");
            l[s + 1..e].join("\n")
        };
        assert_eq!(block(&up.text), block(&old));
        assert!(up.text.contains("set -euo pipefail"));
        assert_eq!(
            check(&up.text).expect("check"),
            Stamp::Current(InstallFramework::Expo)
        );
        assert_eq!(up.new_settings, vec!["EAS_MATCH".to_string()]);
        assert_eq!(up.text.matches(STAMP_PREFIX).count(), 1);
    }

    #[test]
    fn upgrade_without_a_block_fails() {
        let err = upgrade("#!/bin/sh\necho hi\n", InstallFramework::Expo)
            .expect_err("no block SHALL fail");
        assert!(err.to_string().contains("golem:config"), "{err}");
    }

    #[test]
    fn settings_reads_env_defaults_but_not_golem_builtins() {
        let part = "BUILD_MODE=\"${EXPO_BUILD_MODE:-local}\"\nGOLEM_REBUILD=\"${GOLEM_REBUILD:-0}\"\nX=1\n";
        assert_eq!(settings(part), vec!["EXPO_BUILD_MODE".to_string()]);
    }
}
