//! `golem config`: every setting of `~/.golem/config.toml`, shown, read
//! and changed one key at a time or in a menu. It writes only that file:
//! a project's `golem.toml` is a reviewed change in its repository.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use golem_orchestrator::viewer;
use golem_parser::policy::{ActionClass, Mode, Policy, PolicyConfig};
use golem_report::history::Limits;

use crate::policy_cmd::{user_config_path, PolicySource};

/// A setting with one key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fixed {
    Headed,
    Keep,
    MaxAge,
    On,
    Bind,
    TokenTtl,
}

impl Fixed {
    const ALL: [Fixed; 6] = [
        Fixed::Headed,
        Fixed::Keep,
        Fixed::MaxAge,
        Fixed::On,
        Fixed::Bind,
        Fixed::TokenTtl,
    ];

    fn key(self) -> &'static str {
        match self {
            Fixed::Headed => "mcp.headed",
            Fixed::Keep => "results.keep",
            Fixed::MaxAge => "results.max_age",
            Fixed::On => "viewer.on",
            Fixed::Bind => "viewer.bind",
            Fixed::TokenTtl => "viewer.token_ttl",
        }
    }

    /// What the setting takes, for the menu's prompt.
    fn takes(self) -> &'static str {
        match self {
            Fixed::Headed | Fixed::On => "on or off",
            Fixed::Keep => "a whole number of runs, 1 or more",
            Fixed::MaxAge => "d, h or m (\"90d\"), or \"off\"",
            Fixed::Bind => "an address and port (\"127.0.0.1:7777\")",
            Fixed::TokenTtl => "d, h or m (\"7d\")",
        }
    }
}

/// A key of `golem config get|set|unset`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    Fixed(Fixed),
    Class(ActionClass),
    Action(String),
}

impl Key {
    fn parse(s: &str) -> Result<Key> {
        if let Some(fixed) = Fixed::ALL.into_iter().find(|f| f.key() == s) {
            return Ok(Key::Fixed(fixed));
        }
        if let Some(action) = s.strip_prefix("mcp.policy.actions.") {
            if ActionClass::of(action).is_some() {
                return Ok(Key::Action(action.to_string()));
            }
            bail!("{action:?} is not an action");
        }
        if let Some(class) = s.strip_prefix("mcp.policy.") {
            if let Some(class) = ActionClass::parse(class) {
                return Ok(Key::Class(class));
            }
            bail!(
                "{class:?} is not an action class: use one of {}",
                ActionClass::ALL.map(ActionClass::name).join(", ")
            );
        }
        bail!("no setting {s}. Settings: {}", key_list())
    }

    fn name(&self) -> String {
        match self {
            Key::Fixed(f) => f.key().to_string(),
            Key::Class(c) => format!("mcp.policy.{}", c.name()),
            Key::Action(a) => format!("mcp.policy.actions.{a}"),
        }
    }

    /// The tables the key is in, then the key.
    fn path(&self) -> Vec<String> {
        self.name().splitn(4, '.').map(str::to_string).collect()
    }

    /// The class or action of a policy key.
    fn policy_name(&self) -> Option<&str> {
        match self {
            Key::Fixed(_) => None,
            Key::Class(c) => Some(c.name()),
            Key::Action(a) => Some(a),
        }
    }
}

fn key_list() -> String {
    let mut keys: Vec<&str> = vec![
        "mcp.headed",
        "mcp.policy.<class>",
        "mcp.policy.actions.<action>",
    ];
    keys.extend(Fixed::ALL[1..].iter().map(|f| f.key()));
    keys.join(", ")
}

/// Every setting as golem reads it.
#[derive(Debug, Clone)]
struct Values {
    policy: PolicyConfig,
    headed: bool,
    limits: Limits,
    viewer: viewer::Config,
}

/// Read `text` with the readers a run and a session use, so a value they
/// would refuse is refused here with their message.
fn read_values(text: &str) -> Result<Values> {
    let table: toml::Table = text.parse()?;
    Ok(Values {
        policy: PolicyConfig::from_toml(text)?,
        headed: crate::policy_cmd::headed_from(&table)?,
        limits: crate::results_cmd::limits_from(&table)?,
        viewer: viewer::Config::from_table(&table)?,
    })
}

fn duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs.is_multiple_of(3_600) {
        format!("{}h", secs / 3_600)
    } else {
        format!("{}m", secs / 60)
    }
}

fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

impl Values {
    fn show(&self, key: &Key) -> String {
        match key {
            Key::Fixed(Fixed::Headed) => on_off(self.headed).to_string(),
            Key::Fixed(Fixed::On) => on_off(self.viewer.on).to_string(),
            Key::Fixed(Fixed::Keep) => self
                .limits
                .keep
                .map_or_else(|| "no limit".to_string(), |n| n.to_string()),
            Key::Fixed(Fixed::MaxAge) => self
                .limits
                .max_age
                .map_or_else(|| "off".to_string(), duration),
            Key::Fixed(Fixed::Bind) => self.viewer.bind.map_or_else(
                || format!("127.0.0.1:{}", viewer::server::DEFAULT_PORT),
                |a| a.to_string(),
            ),
            Key::Fixed(Fixed::TokenTtl) => duration(self.viewer.token_ttl),
            Key::Class(c) => Policy::configured(&self.policy, c.name())
                .name()
                .to_string(),
            Key::Action(a) => Policy::configured(&self.policy, a).name().to_string(),
        }
    }

    /// What a change to `key` does, for the line `set` and `unset` print.
    fn effect(&self, key: &Key) -> Option<String> {
        let restart = "from the next daemon start";
        Some(match key {
            Key::Fixed(Fixed::Headed) if self.headed => {
                "the next session_open shows its device and browser in windows".into()
            }
            Key::Fixed(Fixed::Headed) => {
                "the next session_open hides its device and browser".into()
            }
            Key::Fixed(Fixed::Keep) => match self.limits.keep {
                Some(n) => format!("a run deletes the oldest runs past {n}"),
                None => "no run is deleted for their number".into(),
            },
            Key::Fixed(Fixed::MaxAge) => match self.limits.max_age {
                Some(d) => format!(
                    "a run deletes runs that started more than {} ago",
                    duration(d)
                ),
                None => "no run is deleted for its age".into(),
            },
            Key::Fixed(Fixed::On) if self.viewer.on => {
                "each run and session prints a URL to watch it in a browser".into()
            }
            Key::Fixed(Fixed::On) => "runs and sessions print no URL to watch them".into(),
            Key::Fixed(Fixed::Bind) => match self.viewer.bind {
                Some(a) if !a.ip().is_loopback() => {
                    format!("other machines can open run URLs over plain HTTP, {restart}")
                }
                _ => format!("only this machine can open run URLs, {restart}"),
            },
            Key::Fixed(Fixed::TokenTtl) => format!(
                "a finished run's URL works until {} after the run started, {restart}",
                duration(self.viewer.token_ttl)
            ),
            Key::Class(_) | Key::Action(_) => return None,
        })
    }
}

/// The user's config file, as text that keeps its comments and layout.
#[derive(Debug, Clone)]
struct Settings {
    path: PathBuf,
    doc: toml_edit::DocumentMut,
    /// A change may make the policy looser: only from a terminal, which an
    /// LLM cannot easily work.
    may_loosen: bool,
}

impl Settings {
    fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let doc = text
            .parse()
            .with_context(|| format!("reading {}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            doc,
            may_loosen: crate::terminal::is_interactive(),
        })
    }

    fn values(&self) -> Result<Values> {
        read_values(&self.doc.to_string())
            .with_context(|| format!("reading {}", self.path.display()))
    }

    fn is_set(&self, key: &Key) -> bool {
        let mut item = self.doc.as_item();
        for name in key.path() {
            match item.get(&name) {
                Some(next) => item = next,
                None => return false,
            }
        }
        true
    }

    /// Set `key` to `raw`, if golem reads the file that results. A value
    /// golem refuses leaves the settings as they were.
    fn set(&mut self, key: &Key, raw: &str) -> Result<()> {
        let value: toml_edit::Value = match key {
            Key::Fixed(f @ (Fixed::Headed | Fixed::On)) => match raw {
                "on" => true.into(),
                "off" => false.into(),
                other => bail!("{} is on or off, not {other:?}", f.key()),
            },
            // Written as text when it is not a number, so the reader names
            // what is wrong with it.
            Key::Fixed(Fixed::Keep) => raw.parse::<i64>().map_or_else(|_| raw.into(), Into::into),
            Key::Class(_) | Key::Action(_) => Mode::parse(raw)?.name().into(),
            Key::Fixed(_) => raw.into(),
        };
        let mut next = self.clone();
        let path = key.path();
        let (leaf, tables) = path.split_last().context("a key has a name")?;
        next.table_mut(tables)?
            .insert(leaf, toml_edit::Item::Value(value));
        next.check_policy(self, key)?;
        *self = next;
        Ok(())
    }

    /// Remove `key`, so its default applies.
    fn unset(&mut self, key: &Key) -> Result<()> {
        let mut next = self.clone();
        let path = key.path();
        let (leaf, tables) = path.split_last().context("a key has a name")?;
        next.remove(tables, leaf);
        next.check_policy(self, key)?;
        *self = next;
        Ok(())
    }

    /// Fail unless golem reads the changed file; and, without a terminal,
    /// when the change makes the policy looser. Compares what the file
    /// says, not the effective policy: a shell that golem raises today
    /// would hide a looser value written now.
    fn check_policy(&self, before: &Settings, key: &Key) -> Result<()> {
        let after = read_values(&self.doc.to_string())?;
        let Some(name) = key.policy_name() else {
            return Ok(());
        };
        let was = read_values(&before.doc.to_string())
            .map(|v| Policy::configured(&v.policy, name))
            .unwrap_or(Mode::Deny);
        let now = Policy::configured(&after.policy, name);
        if now < was && !before.may_loosen {
            bail!(
                "making the policy looser needs a terminal. Without one:\n  \
                 golem config show    # read the policy\n  \
                 or ask the user to run `golem config set {} {}` in a terminal",
                key.name(),
                now.name()
            );
        }
        Ok(())
    }

    /// Remove `leaf` from the tables `names`, then each table it leaves
    /// empty.
    fn remove(&mut self, names: &[String], leaf: &str) {
        fn go(table: &mut dyn toml_edit::TableLike, names: &[String], leaf: &str) {
            match names.split_first() {
                None => {
                    table.remove(leaf);
                }
                Some((first, rest)) => {
                    let Some(inner) = table.get_mut(first).and_then(|i| i.as_table_like_mut())
                    else {
                        return;
                    };
                    go(inner, rest, leaf);
                    if inner.is_empty() {
                        table.remove(first);
                    } else if let Some(t) = table.get_mut(first).and_then(|i| i.as_table_mut()) {
                        if t.iter().all(|(_, item)| item.is_table()) {
                            t.set_implicit(true);
                        }
                    }
                }
            }
        }
        go(self.doc.as_table_mut(), names, leaf);
    }

    fn table_mut(&mut self, names: &[String]) -> Result<&mut toml_edit::Table> {
        let mut table = self.doc.as_table_mut();
        for (i, name) in names.iter().enumerate() {
            table = table
                .entry(name)
                .or_insert_with(|| {
                    let mut new = toml_edit::Table::new();
                    new.set_implicit(true);
                    toml_edit::Item::Table(new)
                })
                .as_table_mut()
                .with_context(|| format!("[{}] is not a table", names[..=i].join(".")))?;
        }
        Ok(table)
    }

    fn save(&self) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.path, self.doc.to_string())
            .with_context(|| format!("writing {}", self.path.display()))
    }
}

/// A project's `golem.toml` and its `[mcp.policy]`.
#[derive(Debug, Clone)]
struct Project {
    path: PathBuf,
    policy: PolicyConfig,
}

impl Project {
    fn find(root: &Path) -> Result<Option<Project>> {
        let path = root.join("golem.toml");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Ok(None);
        };
        let policy = PolicyConfig::from_toml(&text)
            .with_context(|| format!("reading the policy in {}", path.display()))?;
        Ok(Some(Project { path, policy }))
    }

    /// The project's mode for a class or action, when it sets one.
    fn mode(&self, name: &str) -> Option<Mode> {
        self.policy
            .classes
            .get(name)
            .or_else(|| self.policy.actions.get(name))
            .copied()
    }
}

/// `golem config show`: every setting, its value and where the value
/// comes from; the policy as yours, the project's and what applies.
fn render_show(settings: &Settings, project: Option<&Project>, applies: &Policy) -> Result<String> {
    let values = settings.values()?;
    let mut out = String::new();
    let yours = |key: &Key| {
        let value = values.show(key);
        if settings.is_set(key) {
            value
        } else {
            format!("{value} (default)")
        }
    };
    let row = |name: &str, yours: &str, project: Option<&str>, applies: &str, tail: &str| {
        let line = match project {
            Some(p) => format!("  {name:<20} {yours:<18} {p:<9} {applies}{tail}"),
            None => format!("  {name:<20} {yours:<18} {applies}{tail}"),
        };
        format!("{}\n", line.trim_end())
    };
    out.push_str(&match project {
        Some(_) => format!(
            "{:<22} {:<18} {:<9} applies here\n",
            "MCP policy", "yours", "project"
        ),
        None => format!("{:<22} {:<18} applies here\n", "MCP policy", "yours"),
    });
    for class in ActionClass::ALL {
        let project_mode = project.map(|p| p.mode(class.name()).map_or("·", Mode::name));
        out.push_str(&row(
            class.name(),
            &yours(&Key::Class(class)),
            project_mode,
            applies.class_mode(class).name(),
            "",
        ));
    }
    let mut actions: Vec<&String> = values.policy.actions.keys().collect();
    if let Some(p) = project {
        actions.extend(p.policy.actions.keys());
    }
    actions.sort();
    actions.dedup();
    for action in actions {
        let key = Key::Action(action.clone());
        let mine = if settings.is_set(&key) {
            values.show(&key)
        } else {
            "·".to_string()
        };
        let project_mode = project.map(|p| p.mode(action).map_or("·", Mode::name));
        out.push_str(&row(
            action,
            &mine,
            project_mode,
            applies.mode(action).name(),
            "  action",
        ));
    }
    for note in applies.notes() {
        out.push_str(&format!("  note: {note}\n"));
    }
    for (title, keys) in [
        ("Sessions", &[Fixed::Headed][..]),
        ("Results", &[Fixed::Keep, Fixed::MaxAge][..]),
        ("Viewer", &[Fixed::On, Fixed::Bind, Fixed::TokenTtl][..]),
    ] {
        out.push_str(&format!("{title}\n"));
        for f in keys {
            out.push_str(&format!("  {:<20} {}\n", f.key(), yours(&Key::Fixed(*f))));
        }
    }
    out.push_str(&format!(
        "\nyours:   {}   (golem config changes this file)\n",
        settings.path.display()
    ));
    if let Some(p) = project {
        out.push_str(&format!(
            "project: {}   (edit by hand; it can only make the policy stricter)\n",
            p.path.display()
        ));
    }
    Ok(out)
}

/// The line after a change: the key, its value, the file, and what it does.
fn changed(settings: &Settings, key: &Key) -> Result<String> {
    let values = settings.values()?;
    let default = if settings.is_set(key) {
        ""
    } else {
        " (default)"
    };
    let mut line = format!(
        "{} {}{default} in {}",
        key.name(),
        values.show(key),
        settings.path.display()
    );
    if let Some(effect) = values.effect(key) {
        line.push_str(&format!(": {effect}"));
    }
    Ok(line)
}

/// After a policy change: why a different mode applies in this project.
fn policy_note(
    key: &Key,
    values: &Values,
    project: Option<&Project>,
    applies: &Policy,
) -> Vec<String> {
    let Some(name) = key.policy_name() else {
        return Vec::new();
    };
    let yours = Policy::configured(&values.policy, name);
    let here = match key {
        Key::Class(c) => applies.class_mode(*c),
        _ => applies.mode(name),
    };
    if here == yours {
        return Vec::new();
    }
    match project.and_then(|p| p.mode(name)) {
        Some(mode) if mode == here => vec![format!(
            "note: this project's golem.toml sets {name} to {}, so {} applies here",
            mode.name(),
            here.name()
        )],
        _ => applies
            .notes()
            .iter()
            .map(|n| format!("note: {n}"))
            .collect(),
    }
}

/// `golem config`: with no command, a menu of every setting; `show`,
/// `get`, `set` and `unset` for one key or for scripts.
pub fn run(args: &crate::cli::ConfigArgs) -> Result<i32> {
    use crate::cli::ConfigCommand;
    let path = user_config_path()?;
    let mut settings = Settings::load(&path)?;
    let root = crate::project_root_for_policy();
    let project = Project::find(&root)?;
    let applies = || {
        PolicySource {
            user_config: Some(path.clone()),
            ..PolicySource::default()
        }
        .policy(&root)
    };
    match &args.command {
        Some(ConfigCommand::Show) => {
            eprint!("{}", render_show(&settings, project.as_ref(), &applies()?)?);
            Ok(0)
        }
        Some(ConfigCommand::Get { key }) => {
            let key = Key::parse(key)?;
            let value = settings.values()?.show(&key);
            #[allow(clippy::disallowed_macros)]
            {
                println!("{value}");
            }
            Ok(0)
        }
        Some(ConfigCommand::Set { key, value }) => {
            let key = Key::parse(key)?;
            settings.set(&key, value)?;
            settings.save()?;
            report(&settings, &key, project.as_ref(), &applies()?)
        }
        Some(ConfigCommand::Unset { key }) => {
            let key = Key::parse(key)?;
            settings.unset(&key)?;
            settings.save()?;
            report(&settings, &key, project.as_ref(), &applies()?)
        }
        None => interactive(settings, project.as_ref()),
    }
}

fn report(
    settings: &Settings,
    key: &Key,
    project: Option<&Project>,
    applies: &Policy,
) -> Result<i32> {
    eprintln!("{}", changed(settings, key)?);
    for note in policy_note(key, &settings.values()?, project, applies) {
        eprintln!("{note}");
    }
    Ok(0)
}

fn interactive(mut settings: Settings, project: Option<&Project>) -> Result<i32> {
    use dialoguer::theme::ColorfulTheme;
    use dialoguer::Select;
    crate::terminal::require(
        "golem config",
        &[
            ("golem config show", "print every setting"),
            (
                "golem config set KEY VALUE",
                "change one (looser MCP policy needs a terminal)",
            ),
        ],
    )?;
    let theme = ColorfulTheme::default();
    let defaults = read_values("")?;
    loop {
        let values = settings.values()?;
        let mut items = vec![format!(
            "{:<18} {}",
            "MCP policy",
            policy_summary(&values.policy)
        )];
        for f in Fixed::ALL {
            let key = Key::Fixed(f);
            let default = if settings.is_set(&key) {
                ""
            } else {
                " (default)"
            };
            items.push(format!("{:<18} {}{default}", f.key(), values.show(&key)));
        }
        items.push("save and exit".into());
        items.push("exit without saving".into());
        let pick = Select::with_theme(&theme)
            .with_prompt(format!(
                "Your golem settings — writes {}",
                settings.path.display()
            ))
            .items(&items)
            .default(0)
            .interact()?;
        match pick {
            0 => policy_menu(&mut settings, project, &theme)?,
            n if n <= Fixed::ALL.len() => {
                edit(&mut settings, Fixed::ALL[n - 1], &defaults, &theme)?;
            }
            n if n == Fixed::ALL.len() + 1 => {
                settings.save()?;
                eprintln!("saved to {}", settings.path.display());
                return Ok(0);
            }
            _ => return Ok(0),
        }
    }
}

/// The classes set away from their defaults, and how many actions are set.
fn policy_summary(policy: &PolicyConfig) -> String {
    let mut parts: Vec<String> = policy
        .classes
        .iter()
        .map(|(class, mode)| format!("{class} {}", mode.name()))
        .collect();
    match policy.actions.len() {
        0 => {}
        1 => parts.push("1 action".into()),
        n => parts.push(format!("{n} actions")),
    }
    if parts.is_empty() {
        "defaults".into()
    } else {
        parts.join(", ")
    }
}

fn edit(
    settings: &mut Settings,
    f: Fixed,
    defaults: &Values,
    theme: &dialoguer::theme::ColorfulTheme,
) -> Result<()> {
    use dialoguer::{Input, Select};
    let key = Key::Fixed(f);
    let default = defaults.show(&key);
    if matches!(f, Fixed::Headed | Fixed::On) {
        let items = [
            "on".to_string(),
            "off".to_string(),
            format!("default ({default})"),
        ];
        let current = if !settings.is_set(&key) {
            2
        } else if settings.values()?.show(&key) == "on" {
            0
        } else {
            1
        };
        let prompt = if f == Fixed::Headed {
            "mcp.headed — show session_open's device and browser in windows"
        } else {
            "viewer.on — print a URL to watch each run and session in a browser"
        };
        let pick = Select::with_theme(theme)
            .with_prompt(prompt)
            .items(&items)
            .default(current)
            .interact()?;
        return match pick {
            2 => settings.unset(&key),
            n => settings.set(&key, &items[n]),
        };
    }
    let check = settings.clone();
    let raw: String = Input::with_theme(theme)
        .with_prompt(format!(
            "{} — {}; empty for the default ({default})",
            f.key(),
            f.takes()
        ))
        .allow_empty(true)
        .validate_with(|raw: &String| -> std::result::Result<(), String> {
            if raw.trim().is_empty() {
                return Ok(());
            }
            check
                .clone()
                .set(&key, raw.trim())
                .map_err(|e| format!("{e:#}"))
        })
        .interact_text()?;
    if raw.trim().is_empty() {
        settings.unset(&key)
    } else {
        settings.set(&key, raw.trim())
    }
}

fn policy_menu(
    settings: &mut Settings,
    project: Option<&Project>,
    theme: &dialoguer::theme::ColorfulTheme,
) -> Result<()> {
    use dialoguer::Select;
    if let Some(p) = project {
        eprintln!(
            "{} can only make the policy stricter; edit it by hand",
            p.path.display()
        );
    }
    loop {
        let values = settings.values()?;
        for note in Policy::from_user(&values.policy).notes() {
            eprintln!("note: {note}");
        }
        let mut items: Vec<String> = ActionClass::ALL
            .iter()
            .map(|c| {
                let mine = Policy::configured(&values.policy, c.name());
                let theirs = project
                    .and_then(|p| p.mode(c.name()))
                    .filter(|m| *m > mine)
                    .map(|m| format!("  this project: {}", m.name()))
                    .unwrap_or_default();
                format!("{:<16} {:<6}{theirs}", c.name(), mine.name())
            })
            .collect();
        items.push("back".into());
        let pick = Select::with_theme(theme)
            .with_prompt(format!(
                "Your MCP policy — writes {}",
                settings.path.display()
            ))
            .items(&items)
            .default(0)
            .interact()?;
        let Some(class) = ActionClass::ALL.get(pick).copied() else {
            return Ok(());
        };
        let key = Key::Class(class);
        let defaults = read_values("")?;
        let modes = [Mode::Allow, Mode::Ask, Mode::Deny];
        let mut names: Vec<String> = modes.iter().map(|m| m.name().to_string()).collect();
        names.push(format!("default ({})", defaults.show(&key)));
        let current = if settings.is_set(&key) {
            let mine = Policy::configured(&values.policy, class.name());
            modes.iter().position(|m| *m == mine).unwrap_or(0)
        } else {
            modes.len()
        };
        let mode = Select::with_theme(theme)
            .with_prompt(class.name())
            .items(&names)
            .default(current)
            .interact()?;
        match modes.get(mode) {
            Some(m) => settings.set(&key, m.name())?,
            None => settings.unset(&key)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(text: &str) -> (tempfile::TempDir, Settings) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).expect("write");
        let mut settings = Settings::load(&path).expect("load");
        settings.may_loosen = true;
        (dir, settings)
    }

    fn set(settings: &mut Settings, key: &str, value: &str) -> Result<()> {
        settings.set(&Key::parse(key).expect("key"), value)
    }

    #[test]
    fn each_setting_is_set_read_back_and_unset_to_its_default() {
        let (_dir, mut s) = settings("");
        for (key, value, shown, default) in [
            ("mcp.headed", "on", "on", "off"),
            ("results.keep", "50", "50", "no limit"),
            ("results.max_age", "12h", "12h", "90d"),
            ("results.max_age", "off", "off", "90d"),
            ("viewer.on", "on", "on", "off"),
            (
                "viewer.bind",
                "0.0.0.0:7000",
                "0.0.0.0:7000",
                "127.0.0.1:7777",
            ),
            ("viewer.token_ttl", "30m", "30m", "7d"),
            ("mcp.policy.shell", "deny", "deny", "ask"),
            ("mcp.policy.actions.delete_http", "deny", "deny", "ask"),
        ] {
            let k = Key::parse(key).expect("key");
            assert!(!s.is_set(&k), "{key}");
            assert_eq!(s.values().expect("values").show(&k), default, "{key}");
            s.set(&k, value).expect(key);
            assert!(s.is_set(&k), "{key}");
            s.save().expect("save");
            let back = Settings::load(&s.path).expect("load");
            assert_eq!(back.values().expect("values").show(&k), shown, "{key}");
            s.unset(&k).expect(key);
            assert_eq!(s.values().expect("values").show(&k), default, "{key}");
        }
    }

    #[test]
    fn a_change_keeps_the_rest_of_the_file_comments_included() {
        let (_dir, mut s) =
            settings("# mine\n[results]\nkeep = 5 # five\n\n[other]\nkeep = true\n");
        set(&mut s, "results.max_age", "30d").expect("set");
        set(&mut s, "mcp.headed", "on").expect("set");
        let text = s.doc.to_string();
        for kept in ["# mine", "keep = 5 # five", "[other]\nkeep = true"] {
            assert!(text.contains(kept), "{kept:?} in {text}");
        }
        assert!(text.contains("max_age = \"30d\""), "{text}");
        assert!(!text.contains("[mcp]\n\n"), "an empty [mcp] header: {text}");
        s.unset(&Key::parse("mcp.headed").expect("key"))
            .expect("unset");
        s.unset(&Key::parse("results.keep").expect("key"))
            .expect("unset");
        let text = s.doc.to_string();
        assert!(!text.contains("[mcp]"), "an empty table stays: {text}");
        let (_dir, mut s) = settings("[mcp]\nheaded = true\n\n[mcp.policy]\nshell = \"deny\"\n");
        s.unset(&Key::parse("mcp.headed").expect("key"))
            .expect("unset");
        assert_eq!(s.doc.to_string().trim(), "[mcp.policy]\nshell = \"deny\"");
        assert!(text.contains("[results]\nmax_age"), "{text}");
    }

    #[test]
    fn a_value_golem_refuses_is_refused_with_the_runs_message_and_changes_nothing() {
        let (_dir, mut s) = settings("[results]\nkeep = 5\n");
        let before = s.doc.to_string();
        for (key, value, message) in [
            (
                "results.keep",
                "0",
                "keep is a whole number of runs, 1 or more, not 0",
            ),
            (
                "results.keep",
                "many",
                "keep is a whole number of runs, 1 or more",
            ),
            (
                "results.max_age",
                "2w",
                "max_age is a number of days, hours or minutes",
            ),
            ("viewer.bind", "localhost", "bind is an address and port"),
            (
                "viewer.token_ttl",
                "off",
                "token_ttl is a number of days, hours or minutes",
            ),
            ("mcp.headed", "yes", "headed is on or off, not \"yes\""),
            ("mcp.policy.shell", "maybe", "maybe"),
        ] {
            let err = set(&mut s, key, value).expect_err(key);
            assert!(format!("{err:#}").contains(message), "{key}: {err:#}");
            assert_eq!(s.doc.to_string(), before, "{key}");
        }
    }

    #[test]
    fn an_unknown_key_names_every_setting() {
        for (key, message) in [
            ("results.kept", "no setting results.kept. Settings: mcp.headed, mcp.policy.<class>, mcp.policy.actions.<action>, results.keep, results.max_age, viewer.on, viewer.bind, viewer.token_ttl"),
            ("mcp.policy.nope", "\"nope\" is not an action class"),
            ("mcp.policy.actions.nope", "\"nope\" is not an action"),
        ] {
            let err = Key::parse(key).expect_err(key);
            assert!(format!("{err:#}").contains(message), "{key}: {err:#}");
        }
    }

    #[test]
    fn show_marks_defaults_and_puts_the_projects_policy_beside_yours() {
        let (dir, s) = settings(
            "[mcp.policy]\nhttp = \"allow\"\n[mcp.policy.actions]\ndelete_http = \"deny\"\n[results]\nkeep = 50\n",
        );
        std::fs::write(
            dir.path().join("golem.toml"),
            "[mcp.policy]\nemail = \"ask\"\nshell = \"deny\"\n",
        )
        .expect("project");
        let project = Project::find(dir.path()).expect("project");
        let applies = PolicySource {
            user_config: Some(s.path.clone()),
            ..PolicySource::default()
        }
        .policy(dir.path())
        .expect("policy");
        let out = render_show(&s, project.as_ref(), &applies).expect("show");
        let line = |name: &str| {
            out.lines()
                .find(|l| l.trim_start().starts_with(&format!("{name} ")))
                .unwrap_or_else(|| panic!("{name} in {out}"))
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(line("MCP policy"), "MCP policy yours project applies here");
        assert_eq!(line("read"), "read allow (default) · allow");
        assert_eq!(line("http"), "http allow · allow");
        assert_eq!(line("email"), "email allow (default) ask ask");
        assert_eq!(line("shell"), "shell ask (default) deny deny");
        assert_eq!(line("delete_http"), "delete_http deny · deny action");
        assert_eq!(line("mcp.headed"), "mcp.headed off (default)");
        assert_eq!(line("results.keep"), "results.keep 50");
        assert_eq!(line("results.max_age"), "results.max_age 90d (default)");
        assert_eq!(line("viewer.bind"), "viewer.bind 127.0.0.1:7777 (default)");
        assert_eq!(line("viewer.token_ttl"), "viewer.token_ttl 7d (default)");
        assert!(out.contains("(golem config changes this file)"), "{out}");
        assert!(out.contains("golem.toml   (edit by hand"), "{out}");

        let out = render_show(&s, None, &applies).expect("show");
        assert_eq!(line_of(&out, "MCP policy"), "MCP policy yours applies here");
        assert!(!out.contains("project:"), "{out}");
    }

    fn line_of(out: &str, name: &str) -> String {
        out.lines()
            .find(|l| l.trim_start().starts_with(name))
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn a_policy_change_the_project_overrides_says_what_applies_here() {
        let (dir, mut s) = settings("");
        std::fs::write(
            dir.path().join("golem.toml"),
            "[mcp.policy]\nemail = \"ask\"\n",
        )
        .expect("project");
        let project = Project::find(dir.path()).expect("project");
        let key = Key::parse("mcp.policy.email").expect("key");
        let notes = |s: &Settings| {
            s.save().expect("save");
            let applies = PolicySource {
                user_config: Some(s.path.clone()),
                ..PolicySource::default()
            }
            .policy(dir.path())
            .expect("policy");
            policy_note(
                &key,
                &s.values().expect("values"),
                project.as_ref(),
                &applies,
            )
        };
        s.set(&key, "deny").expect("stricter");
        assert!(notes(&s).is_empty(), "yours is the stricter, so it applies");
        s.set(&key, "allow").expect("looser, from a terminal");
        assert_eq!(
            notes(&s),
            ["note: this project's golem.toml sets email to ask, so ask applies here"]
        );
        assert_eq!(
            changed(&s, &key).expect("line"),
            format!("mcp.policy.email allow in {}", s.path.display())
        );
    }

    #[test]
    fn loosening_the_policy_without_a_terminal_is_refused() {
        let (_dir, mut s) = settings("[mcp.policy]\nshell = \"deny\"\n");
        s.may_loosen = false;
        set(&mut s, "mcp.policy.email", "deny").expect("stricter is fine");
        for (key, value) in [
            ("mcp.policy.shell", Some("allow")),
            ("mcp.policy.shell", None),
        ] {
            let k = Key::parse(key).expect("key");
            let err = match value {
                Some(v) => s.set(&k, v),
                None => s.unset(&k),
            }
            .expect_err("looser");
            assert!(
                format!("{err:#}").contains("making the policy looser needs a terminal"),
                "{err:#}"
            );
        }
        assert!(s.doc.to_string().contains("shell = \"deny\""));
    }

    #[test]
    fn a_change_says_what_it_does() {
        let (_dir, mut s) = settings("");
        set(&mut s, "results.keep", "50").expect("set");
        let line = changed(&s, &Key::parse("results.keep").expect("key")).expect("line");
        assert_eq!(
            line,
            format!(
                "results.keep 50 in {}: a run deletes the oldest runs past 50",
                s.path.display()
            )
        );
        s.unset(&Key::parse("results.keep").expect("key"))
            .expect("unset");
        let line = changed(&s, &Key::parse("results.keep").expect("key")).expect("line");
        assert!(
            line.starts_with("results.keep no limit (default) in "),
            "{line}"
        );
    }

    #[test]
    fn the_cli_reference_lists_every_setting() {
        let doc = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/cli-reference.md"),
        )
        .expect("cli-reference");
        let section = doc
            .split("## `golem config`")
            .nth(1)
            .and_then(|s| s.split("\n## ").next())
            .expect("the golem config section");
        for key in Fixed::ALL
            .map(Fixed::key)
            .into_iter()
            .chain(["mcp.policy.<class>", "mcp.policy.actions.<action>"])
        {
            assert!(section.contains(&format!("`{key}`")), "{key} in {section}");
        }
    }
}
