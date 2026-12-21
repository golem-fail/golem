//! The policy for what an LLM may run through `golem mcp`, and `headed`:
//! where they are read from. `golem config` changes them.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use golem_parser::policy::{ActionClass, Mode, Policy, PolicyConfig};

/// Where `golem mcp` reads the policy from.
#[derive(Debug, Clone, Default)]
pub struct PolicySource {
    /// The user's config. `None` reads none, so the defaults apply: the
    /// tests must not read the config of the machine they run on.
    pub user_config: Option<PathBuf>,
    /// `--deny` and `--ask`: classes or actions, only stricter.
    pub deny: Vec<String>,
    pub ask: Vec<String>,
}

impl PolicySource {
    /// The policy for a session in `project_root`: the defaults, the
    /// user's config over them, then the project `golem.toml` and the
    /// arguments, which can only make it stricter.
    pub fn policy(&self, project_root: &Path) -> Result<Policy> {
        let user = match &self.user_config {
            Some(path) => read_config(path)?,
            None => PolicyConfig::default(),
        };
        let mut policy = Policy::from_user(&user);
        let project = project_root.join("golem.toml");
        if let Ok(text) = std::fs::read_to_string(&project) {
            policy.tighten(
                &PolicyConfig::from_toml(&text)
                    .with_context(|| format!("reading the policy in {}", project.display()))?,
            );
        }
        policy.tighten(&self.arguments()?);
        Ok(policy)
    }

    /// The user config's `[mcp] headed`: show the device and the browser in
    /// windows. Off with no user config.
    pub fn headed(&self) -> Result<bool> {
        match &self.user_config {
            Some(path) => read_headed(path),
            None => Ok(false),
        }
    }

    fn arguments(&self) -> Result<PolicyConfig> {
        let mut config = PolicyConfig::default();
        for (names, mode) in [(&self.ask, Mode::Ask), (&self.deny, Mode::Deny)] {
            for name in names {
                set(&mut config, name, mode)?;
            }
        }
        Ok(config)
    }
}

pub use golem_orchestrator::viewer::user_config_path;

/// The `[mcp.policy]` of the file at `path`; none when there is no file.
fn read_config(path: &Path) -> Result<PolicyConfig> {
    match std::fs::read_to_string(path) {
        Ok(text) => PolicyConfig::from_toml(&text)
            .with_context(|| format!("reading the policy in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PolicyConfig::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The `[mcp] headed` of the file at `path`; off when there is no file.
fn read_headed(path: &Path) -> Result<bool> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let doc: toml::Table = text
        .parse()
        .with_context(|| format!("reading {}", path.display()))?;
    headed_from(&doc).with_context(|| format!("reading {}", path.display()))
}

/// The `[mcp] headed` of a config file; off when it is not set.
pub(crate) fn headed_from(doc: &toml::Table) -> Result<bool> {
    match doc.get("mcp").and_then(|m| m.get("headed")) {
        None => Ok(false),
        Some(toml::Value::Boolean(on)) => Ok(*on),
        Some(other) => bail!("[mcp] headed is true or false, not {other}"),
    }
}

/// Set `name`, a class or an action, to `mode` in `config`.
fn set(config: &mut PolicyConfig, name: &str, mode: Mode) -> Result<()> {
    if ActionClass::parse(name).is_some() {
        config.classes.insert(name.to_string(), mode);
    } else if ActionClass::of(name).is_some() {
        config.actions.insert(name.to_string(), mode);
    } else {
        bail!(
            "{name:?} is not an action class or an action. Classes: {}",
            ActionClass::ALL.map(ActionClass::name).join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_project_and_the_arguments_only_tighten_the_user_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "[mcp.policy]\nshell = \"allow\"\nhttp = \"allow\"\n").expect("user");
        std::fs::write(
            dir.path().join("golem.toml"),
            "[mcp.policy]\nshell = \"allow\"\nemail = \"ask\"\n",
        )
        .expect("project");
        let source = PolicySource {
            user_config: Some(user),
            deny: vec!["delete_http".into()],
            ask: Vec::new(),
        };
        let policy = source.policy(dir.path()).expect("policy");
        assert_eq!(policy.mode("get_http"), Mode::Allow);
        assert_eq!(policy.mode("delete_http"), Mode::Deny);
        assert_eq!(policy.mode("create_inbox"), Mode::Ask);
        assert_eq!(
            policy.mode("bash"),
            Mode::Deny,
            "delete_http deny SHALL raise shell to deny"
        );
    }

    #[test]
    fn no_user_config_means_the_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = PolicySource::default().policy(dir.path()).expect("policy");
        assert_eq!(policy, Policy::default());
    }

    #[test]
    fn headed_is_off_until_the_user_config_turns_it_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        assert!(!PolicySource::default().headed().expect("no config"));
        let source = PolicySource {
            user_config: Some(path.clone()),
            ..PolicySource::default()
        };
        assert!(!source.headed().expect("no file"));
        std::fs::write(&path, "[mcp]\nheaded = true\n").expect("write");
        assert!(source.headed().expect("on"));
        std::fs::write(&path, "[mcp]\nheaded = false\n").expect("write");
        assert!(!source.headed().expect("off"));
    }

    #[test]
    fn a_headed_that_is_not_a_bool_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[mcp]\nheaded = \"yes\"\n").expect("write");
        let err = read_headed(&path).expect_err("a string");
        assert!(format!("{err:#}").contains("true or false"), "{err:#}");
    }
}
