//! A session's flow draft: the `.test.toml` an LLM builds while it works.
//!
//! The draft is a `toml_edit` document, so a draft that starts from an
//! existing flow file keeps that file's comments, key order and whitespace
//! byte for byte; edits only add. Each step that passes in the session is
//! recorded at the insertion point, in the canonical one-line form.
//!
//! TOML allows a block to hold its steps either as `steps = [ … ]` or as
//! `[[block.steps]]` tables, but not both in one block. A recorded step
//! takes the form its block already uses; a new block uses the inline
//! array.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use toml_edit::{ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value};

mod edit;
mod reuse;
mod setup;
mod status;
pub use reuse::{
    all_fixtures, all_mixins, fixtures_for, mixins_for, FixtureMatch, FixtureValue, Mixin,
    MixinMatch, Place,
};
pub use status::{StatusCounts, StepStatus, StepsQuery};

/// Where the next recorded step goes: a block, and a position in its steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insertion {
    /// Index into the `[[block]]` array.
    pub block: usize,
    /// Index in the block's steps; `None` appends.
    pub at: Option<usize>,
}

/// A flow draft.
#[derive(Debug, Clone)]
pub struct Draft {
    doc: DocumentMut,
    /// The flow file the session opened from, and every file it exported
    /// to: writing over these needs no `overwrite`.
    own: Vec<PathBuf>,
    insertion: Option<Insertion>,
    /// The status of each step, by block index then step index; kept in
    /// step with the `[[block]]` tables.
    status: Vec<Vec<StepStatus>>,
}

/// What an export wrote.
#[derive(Debug, Clone)]
pub struct Exported {
    pub path: PathBuf,
    pub steps: usize,
    /// How many steps have each status.
    pub counts: StatusCounts,
    /// Each unverified step, as `block:step line`.
    pub unverified: Vec<String>,
    /// What `golem run` would warn about the flow.
    pub warnings: Vec<String>,
}

impl Draft {
    /// An empty draft: `[flow]` with `name`, and one `[[flow.apps]]` entry
    /// for the app the session drives when there is one.
    ///
    /// `app` is (name, bundle, os); `bundle` only when `golem.toml` does not
    /// register the app.
    pub fn new(name: &str, app: Option<(&str, Option<&str>, &str)>) -> Draft {
        let mut text = format!("[flow]\nname = {}\n", toml_string(name));
        if let Some((app_name, bundle, os)) = app {
            text.push_str(&format!(
                "\n[[flow.apps]]\nname = {}\n",
                toml_string(app_name)
            ));
            if let Some(bundle) = bundle {
                text.push_str(&format!("bundle = {}\n", toml_string(bundle)));
            }
            text.push_str(&format!(
                "[[flow.apps.devices]]\nos = {}\n",
                toml_string(os)
            ));
        }
        Draft {
            doc: text.parse().unwrap_or_default(),
            own: Vec::new(),
            insertion: None,
            status: Vec::new(),
        }
    }

    /// A draft of an existing flow file, to add to.
    pub fn from_file(path: &Path) -> Result<Draft> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let mut draft = Draft {
            doc: text
                .parse()
                .with_context(|| format!("failed to parse {}", path.display()))?,
            own: vec![path.to_path_buf()],
            insertion: None,
            status: Vec::new(),
        };
        draft.status = (0..draft.block_count())
            .map(|b| {
                (0..draft.steps_len(b))
                    .map(|i| {
                        if draft.has_marker(b, i) {
                            StepStatus::Unverified
                        } else {
                            StepStatus::NotRun
                        }
                    })
                    .collect()
            })
            .collect();
        Ok(draft)
    }

    /// The draft as TOML text.
    /// The flow file the session opened from, and each file it exported.
    pub fn own_files(&self) -> &[PathBuf] {
        &self.own
    }

    pub fn text(&self) -> String {
        self.doc.to_string()
    }

    pub fn insertion(&self) -> Option<&Insertion> {
        self.insertion.as_ref()
    }

    /// Where the next step goes, for people: `block "main", before step 3`.
    pub fn describe_insertion(&self) -> String {
        let Some(ins) = &self.insertion else {
            return "a new block \"main\", which the next act makes".to_string();
        };
        let name = self
            .blocks()
            .and_then(|b| b.get(ins.block))
            .and_then(|b| b.get("name"))
            .and_then(Item::as_str)
            .unwrap_or("?");
        match ins.at {
            Some(at) => format!("block {name:?}, before step {}", at + 1),
            None => format!("the end of block {name:?}"),
        }
    }

    /// Record the next steps before the 1-based `step` of block `name`, or
    /// at its end.
    pub fn insert_at(&mut self, name: &str, step: Option<usize>) -> Result<()> {
        let block = self
            .block_index(name)
            .with_context(|| format!("the draft has no block named {name:?}"))?;
        self.insertion = Some(Insertion {
            block,
            at: step.map(|s| s.saturating_sub(1)),
        });
        Ok(())
    }

    /// Record the next steps at the end of the last block.
    pub fn insert_at_end(&mut self) {
        self.insertion = self
            .blocks()
            .map(|b| b.len())
            .filter(|n| *n > 0)
            .map(|n| Insertion {
                block: n - 1,
                at: None,
            });
    }

    /// Record a step that passed: `line` in the canonical one-line form,
    /// with `comment` on its own line above it.
    pub fn record(&mut self, line: &str, comment: Option<&str>) -> Result<()> {
        self.record_as(line, comment, StepStatus::Passed)
    }

    fn record_as(&mut self, line: &str, comment: Option<&str>, status: StepStatus) -> Result<()> {
        let step: Value = line
            .parse()
            .with_context(|| format!("not a one-line step: {line}"))?;
        let Value::InlineTable(step) = step else {
            bail!("not a one-line step: {line}");
        };
        let insertion = match self.insertion.clone() {
            Some(i) => i,
            None => {
                self.new_block("main")?;
                self.insertion
                    .clone()
                    .context("a new block sets the insertion point")?
            }
        };
        let at = self.insert_step(&insertion, step, comment)?;
        self.insertion = Some(Insertion {
            block: insertion.block,
            at: insertion.at.map(|_| at + 1),
        });
        self.reparse()?;
        if let Some(statuses) = self.status.get_mut(insertion.block) {
            statuses.insert(at.min(statuses.len()), status);
        }
        self.after_change(insertion.block, at, at + 1)
    }

    /// Record a step that did not run, marked `# unverified`.
    pub fn record_unverified(&mut self, line: &str, comment: Option<&str>) -> Result<()> {
        let marked = match comment {
            Some(c) => format!("unverified: {c}"),
            None => "unverified".to_string(),
        };
        self.record_as(line, Some(&marked), StepStatus::Unverified)
    }

    /// Add a `[[block]]` named `name` at the end, in the inline-array form,
    /// and move the insertion point to it.
    pub fn new_block(&mut self, name: &str) -> Result<()> {
        if self.block_index(name).is_some() {
            bail!("the draft already has a block named {name:?}");
        }
        let mut table = Table::new();
        table.insert("name", toml_edit::value(name));
        let mut steps = toml_edit::Array::new();
        steps.set_trailing("\n");
        steps.set_trailing_comma(true);
        table.insert("steps", Item::Value(Value::Array(steps)));
        table.decor_mut().set_prefix("\n");
        let root = self.doc.as_table_mut();
        if !root.contains_key("block") {
            root.insert("block", Item::ArrayOfTables(ArrayOfTables::new()));
        }
        let blocks = root["block"]
            .as_array_of_tables_mut()
            .context("`block` is not an array of tables")?;
        blocks.push(table);
        let index = blocks.len() - 1;
        self.reparse()?;
        self.status.resize_with(index + 1, Vec::new);
        self.insertion = Some(Insertion {
            block: index,
            at: None,
        });
        Ok(())
    }

    /// Check the draft as `golem run` would, then write it to `path`.
    /// Refuses to replace a file the session did not open from unless
    /// `overwrite`.
    pub fn export(
        &mut self,
        path: &Path,
        overwrite: bool,
        project_root: &Path,
    ) -> Result<Exported> {
        let text = self.text();
        let flow = golem_parser::parse_flow(&text).context("the draft does not parse as a flow")?;
        let warnings = crate::plan::check_flow_text(&text, path, project_root)?;
        let same_as_source = self.own.iter().any(|s| same_file(s, path));
        if path.exists() && !same_as_source && !overwrite {
            bail!(
                "{} exists and the session did not open from it; pass overwrite = true to replace it",
                path.display()
            );
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create {}", dir.display()))?;
        }
        std::fs::write(path, &text)
            .with_context(|| format!("failed to write {}", path.display()))?;
        if !same_as_source {
            self.own.push(path.to_path_buf());
        }
        let unverified = self
            .addresses()
            .into_iter()
            .filter(|(b, i)| self.status_of(*b, *i) == Some(StepStatus::Unverified))
            .map(|(b, i)| format!("{} {}", self.address(b, i), self.step_line(b, i)))
            .collect();
        Ok(Exported {
            path: path.to_path_buf(),
            steps: flow.block.iter().map(|b| b.steps.len()).sum(),
            counts: self.counts(),
            unverified,
            warnings,
        })
    }

    fn blocks(&self) -> Option<&ArrayOfTables> {
        self.doc.get("block").and_then(Item::as_array_of_tables)
    }

    fn block_index(&self, name: &str) -> Option<usize> {
        self.blocks()?
            .iter()
            .position(|b| b.get("name").and_then(Item::as_str) == Some(name))
    }

    /// Insert `step` into the block, in the form the block already uses.
    /// Returns the index it went to.
    fn insert_step(
        &mut self,
        ins: &Insertion,
        step: InlineTable,
        comment: Option<&str>,
    ) -> Result<usize> {
        self.insert_step_in("block", ins.block, ins.at, step, comment)
    }

    /// Insert `step` into the steps of table `index` of the `array_key`
    /// array of tables (`block` or `teardown`), in the form that table
    /// already uses. Returns the index it went to.
    fn insert_step_in(
        &mut self,
        array_key: &str,
        index: usize,
        at: Option<usize>,
        step: InlineTable,
        comment: Option<&str>,
    ) -> Result<usize> {
        let ins = Insertion { block: index, at };
        let block = self
            .doc
            .get_mut(array_key)
            .and_then(Item::as_array_of_tables_mut)
            .and_then(|b| b.get_mut(ins.block))
            .context("the draft has no such table to insert into")?;
        match block.get("steps") {
            None => {
                let mut steps = toml_edit::Array::new();
                steps.set_trailing("\n");
                steps.set_trailing_comma(true);
                block.insert("steps", Item::Value(Value::Array(steps)));
            }
            Some(Item::Value(Value::Array(_))) | Some(Item::ArrayOfTables(_)) => {}
            Some(_) => bail!("the block's `steps` is neither an array nor [[block.steps]] tables"),
        }
        if let Some(Item::Value(Value::Array(steps))) = block.get_mut("steps") {
            expand_one_line(steps);
            let at = ins.at.unwrap_or(steps.len()).min(steps.len());
            let indent = element_indent(steps);
            let mut value = Value::InlineTable(step);
            // Appending after the last element: a comment that ends its line
            // lives in the array's trailing text, so it moves to the new
            // element's prefix to stay on its line.
            let lead = if at == steps.len() && !steps.is_empty() {
                let trailing = steps.trailing().as_str().unwrap_or("\n").to_string();
                let kept = trailing.trim_end_matches([' ', '\t']);
                if kept.ends_with('\n') {
                    kept.to_string()
                } else {
                    format!("{kept}\n")
                }
            } else {
                "\n".to_string()
            };
            let prefix = match comment {
                Some(c) => format!("{lead}{indent}# {}\n{indent}", one_line(c)),
                None => format!("{lead}{indent}"),
            };
            if at == steps.len() {
                steps.set_trailing("\n");
            }
            value.decor_mut().set_prefix(prefix);
            value.decor_mut().set_suffix("");
            steps.insert_formatted(at, value);
            if steps.trailing().as_str().is_none_or(|t| !t.contains('\n')) {
                steps.set_trailing("\n");
            }
            steps.set_trailing_comma(true);
            return Ok(at);
        }
        // `[[block.steps]]`: tables print in document order, so the new one
        // takes the position of the table it goes before, and every later
        // table moves down one.
        let tables = block
            .get("steps")
            .and_then(Item::as_array_of_tables)
            .context("`steps` changed form")?;
        let mut positions: Vec<usize> = tables.iter().filter_map(Table::position).collect();
        positions.sort_unstable();
        let at = ins.at.unwrap_or(positions.len()).min(positions.len());
        let position = match positions.get(at) {
            Some(p) => *p,
            None => positions.last().map_or(0, |p| p + 1),
        };
        bump_positions(self.doc.as_item_mut(), position);
        let mut table = Table::new();
        for (key, v) in step.iter() {
            let mut v = v.clone();
            v.decor_mut().clear();
            table.insert(key, Item::Value(v));
        }
        table.decor_mut().set_prefix(match comment {
            Some(c) => format!("\n# {}\n", one_line(c)),
            None => "\n".to_string(),
        });
        table.set_position(position);
        self.doc
            .get_mut(array_key)
            .and_then(Item::as_array_of_tables_mut)
            .and_then(|b| b.get_mut(ins.block))
            .and_then(|b| b.get_mut("steps"))
            .and_then(Item::as_array_of_tables_mut)
            .context("`steps` changed form")?
            .push(table);
        Ok(at)
    }

    /// Parse the text again, so the document's order matches what it prints.
    fn reparse(&mut self) -> Result<()> {
        self.doc = self
            .doc
            .to_string()
            .parse()
            .context("the draft no longer parses")?;
        Ok(())
    }
}

/// A one-line `steps = [{ … }]` has no room for a comment line: it becomes
/// one step per line, the house form, and only its own lines change.
fn expand_one_line(steps: &mut toml_edit::Array) {
    let single_line = !steps.is_empty()
        && !steps.iter().any(|v| {
            v.decor()
                .prefix()
                .and_then(|p| p.as_str())
                .is_some_and(|p| p.contains('\n'))
        });
    if single_line {
        for v in steps.iter_mut() {
            v.decor_mut().set_prefix("\n  ");
            v.decor_mut().set_suffix("");
        }
        steps.set_trailing("\n");
        steps.set_trailing_comma(true);
    }
}

/// The indent of an array's elements, from its first element; two spaces
/// when it has none.
fn element_indent(steps: &toml_edit::Array) -> String {
    steps
        .iter()
        .next()
        .and_then(|v| v.decor().prefix())
        .and_then(|p| p.as_str())
        .filter(|p| p.contains('\n'))
        .and_then(|p| p.rsplit('\n').next())
        .filter(|i| i.chars().all(|c| c == ' ' || c == '\t'))
        .map_or_else(|| "  ".to_string(), str::to_string)
}

fn bump_positions(item: &mut Item, from: usize) {
    let bump = |t: &mut Table| {
        if let Some(p) = t.position() {
            if p >= from {
                t.set_position(p + 1);
            }
        }
    };
    match item {
        Item::Table(t) => {
            bump(t);
            for (_, v) in t.iter_mut() {
                bump_positions(v, from);
            }
        }
        Item::ArrayOfTables(a) => {
            for t in a.iter_mut() {
                bump(t);
                for (_, v) in t.iter_mut() {
                    bump_positions(v, from);
                }
            }
        }
        _ => {}
    }
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

fn toml_string(s: &str) -> String {
    Value::from(s).to_string().trim().to_string()
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The `[flow]` fields `flow_set` changes; `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct FlowSet {
    pub name: Option<String>,
    pub tags: Option<Vec<String>>,
    /// Merged into `[flow] vars`.
    pub vars: Option<serde_json::Map<String, serde_json::Value>>,
    pub explicit_only: Option<bool>,
    pub start: Option<String>,
}

/// The three ways a flow reuses another file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReuseKind {
    Mixin,
    Fixture,
    Subflow,
}

/// A file a flow can reuse: a mixin with the `${var}`s it uses, a fixture
/// with its keys, or a subflow (`explicit_only = true`) with the
/// `${var}`s it reads but does not set itself.
#[derive(Debug, Clone)]
pub struct Reusable {
    pub kind: ReuseKind,
    pub name: String,
    pub path: PathBuf,
    /// Vars for a mixin or subflow, keys for a fixture.
    pub names: Vec<String>,
    /// Why the file could not be read, when it could not.
    pub problem: Option<String>,
}

impl Draft {
    /// Set fields of `[flow]`.
    pub fn flow_set(&mut self, set: &FlowSet) -> Result<()> {
        let flow = self.flow_table()?;
        if let Some(name) = &set.name {
            flow.insert("name", toml_edit::value(name.as_str()));
        }
        if let Some(tags) = &set.tags {
            let mut array = toml_edit::Array::new();
            for t in tags {
                array.push(t.as_str());
            }
            flow.insert("tags", Item::Value(Value::Array(array)));
        }
        if let Some(explicit_only) = set.explicit_only {
            flow.insert("explicit_only", toml_edit::value(explicit_only));
        }
        if let Some(start) = &set.start {
            flow.insert("start", toml_edit::value(start.as_str()));
        }
        if let Some(vars) = &set.vars {
            match flow.get_mut("vars") {
                Some(Item::Table(t)) => {
                    for (k, v) in vars {
                        t.insert(k, Item::Value(json_to_value(v)?));
                    }
                }
                Some(Item::Value(Value::InlineTable(t))) => {
                    for (k, v) in vars {
                        t.insert(k, json_to_value(v)?);
                    }
                }
                _ => {
                    let mut t = InlineTable::new();
                    for (k, v) in vars {
                        t.insert(k, json_to_value(v)?);
                    }
                    flow.insert("vars", Item::Value(Value::InlineTable(t)));
                }
            }
        }
        self.reparse()
    }

    /// Add or replace the `[[flow.apps]]` entry named `app.name`: `bundle`,
    /// `install_script`, `devices` (a list of constraint tables) and
    /// `permissions`. These can differ from the device the session uses.
    pub fn app_set(&mut self, app: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
        let name = app
            .get("name")
            .and_then(serde_json::Value::as_str)
            .context("an app needs a `name`")?
            .to_string();
        let existing = self
            .doc
            .get("flow")
            .and_then(|f| f.get("apps"))
            .and_then(Item::as_array_of_tables)
            .and_then(|apps| {
                apps.iter()
                    .position(|a| a.get("name").and_then(Item::as_str) == Some(name.as_str()))
            });
        let fill = |t: &mut Table| -> Result<()> {
            for (key, v) in app {
                if key == "name" {
                    continue;
                }
                t.insert(key, Item::Value(json_to_value(v)?));
            }
            Ok(())
        };
        match existing {
            Some(i) => {
                let t = self
                    .doc
                    .get_mut("flow")
                    .and_then(|f| f.get_mut("apps"))
                    .and_then(Item::as_array_of_tables_mut)
                    .and_then(|a| a.get_mut(i))
                    .context("the app went away")?;
                fill(t)?;
            }
            None => {
                let position = self.max_position_in("flow").map_or(1, |p| p + 1);
                bump_positions(self.doc.as_item_mut(), position);
                let mut t = Table::new();
                t.insert("name", toml_edit::value(name.as_str()));
                fill(&mut t)?;
                t.decor_mut().set_prefix("\n");
                t.set_position(position);
                let flow = self.flow_table()?;
                if !flow.contains_key("apps") {
                    flow.insert("apps", Item::ArrayOfTables(ArrayOfTables::new()));
                }
                flow["apps"]
                    .as_array_of_tables_mut()
                    .context("`flow.apps` is not [[flow.apps]] tables")?
                    .push(t);
            }
        }
        self.reparse()
    }

    /// Move the insertion point to the end of block `name`, creating the
    /// block when the draft has none by that name. `next` sets the block
    /// that follows it.
    pub fn block_begin(&mut self, name: &str, next: Option<&str>) -> Result<()> {
        if self.block_index(name).is_some() {
            self.insert_at(name, None)?;
        } else {
            self.new_block(name)?;
        }
        if next.is_some() {
            self.block_link(name, next, None)?;
        }
        Ok(())
    }

    /// Set `next` on block `name`, and replace its branches with
    /// `branches`: each a table with a condition (`if_visible`,
    /// `if_not_visible`, `if_alert`, or `if_var` with `equals`, `matches` or
    /// `gte`) and a `goto`; a last arm with no condition is the else. An
    /// empty list removes them; `None` keeps them.
    pub fn block_link(
        &mut self,
        name: &str,
        next: Option<&str>,
        branches: Option<&[serde_json::Value]>,
    ) -> Result<()> {
        let index = self
            .block_index(name)
            .with_context(|| format!("the draft has no block named {name:?}"))?;
        self.checked(|d| d.link(index, name, next, branches))?;
        self.reparse()
    }

    fn link(
        &mut self,
        index: usize,
        name: &str,
        next: Option<&str>,
        branches: Option<&[serde_json::Value]>,
    ) -> Result<()> {
        let block = self
            .doc
            .get_mut("block")
            .and_then(Item::as_array_of_tables_mut)
            .and_then(|b| b.get_mut(index))
            .context("the block went away")?;
        if let Some(next) = next {
            block.insert("next", toml_edit::value(next));
        }
        let Some(branches) = branches else {
            return Ok(());
        };
        if matches!(block.get("branch"), Some(Item::ArrayOfTables(_))) {
            bail!("block {name:?} writes its branches as [[block.branch]] tables; edit them in the file");
        }
        if branches.is_empty() {
            block.remove("branch");
            return Ok(());
        }
        let mut array = toml_edit::Array::new();
        for b in branches {
            let Value::InlineTable(t) = json_to_value(b)? else {
                bail!("a branch is a table: {{ if_visible = \"…\", goto = \"…\" }}");
            };
            let mut v = Value::InlineTable(t);
            v.decor_mut().set_prefix("\n  ");
            array.push_formatted(v);
        }
        array.set_trailing("\n");
        array.set_trailing_comma(true);
        block.insert("branch", Item::Value(Value::Array(array)));
        Ok(())
    }

    /// Add a step to the first `[[teardown]]`, creating one when the draft
    /// has none. The step does not run.
    pub fn teardown_add(&mut self, line: &str, comment: Option<&str>) -> Result<()> {
        let step = parse_inline(line)?;
        if self
            .doc
            .get("teardown")
            .and_then(Item::as_array_of_tables)
            .is_none_or(|t| t.is_empty())
        {
            let position = self.max_position_in_doc().map_or(1, |p| p + 1);
            let mut t = Table::new();
            let mut steps = toml_edit::Array::new();
            steps.set_trailing("\n");
            steps.set_trailing_comma(true);
            t.insert("steps", Item::Value(Value::Array(steps)));
            t.decor_mut().set_prefix("\n");
            t.set_position(position);
            let root = self.doc.as_table_mut();
            if !root.contains_key("teardown") {
                root.insert("teardown", Item::ArrayOfTables(ArrayOfTables::new()));
            }
            root["teardown"]
                .as_array_of_tables_mut()
                .context("`teardown` is not [[teardown]] tables")?
                .push(t);
        }
        self.insert_step_in("teardown", 0, None, step, comment)?;
        self.reparse()
    }

    /// Add a `[[data]]` row.
    pub fn data_add(&mut self, row: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
        if row.is_empty() {
            bail!("a data row needs at least one column");
        }
        let position = self.max_position_in_doc().map_or(1, |p| p + 1);
        let mut t = Table::new();
        for (k, v) in row {
            // Rows are string maps: a number or a bool becomes its text.
            let text = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            t.insert(k, toml_edit::value(text));
        }
        t.decor_mut().set_prefix("\n");
        t.set_position(position);
        let root = self.doc.as_table_mut();
        if !root.contains_key("data") {
            root.insert("data", Item::ArrayOfTables(ArrayOfTables::new()));
        }
        root["data"]
            .as_array_of_tables_mut()
            .context("`data` is not [[data]] tables")?
            .push(t);
        self.reparse()
    }

    fn flow_table(&mut self) -> Result<&mut Table> {
        let root = self.doc.as_table_mut();
        if !root.contains_key("flow") {
            root.insert("flow", Item::Table(Table::new()));
        }
        root["flow"].as_table_mut().context("`flow` is not a table")
    }

    fn max_position_in(&self, key: &str) -> Option<usize> {
        self.doc.get(key).and_then(max_position)
    }

    fn max_position_in_doc(&self) -> Option<usize> {
        max_position(self.doc.as_item())
    }
}

/// The largest table position in `item` and the tables under it.
fn max_position(item: &Item) -> Option<usize> {
    let of_table = |t: &Table| {
        t.iter()
            .filter_map(|(_, v)| max_position(v))
            .chain(t.position())
            .max()
    };
    match item {
        Item::Table(t) => of_table(t),
        Item::ArrayOfTables(a) => a.iter().filter_map(of_table).max(),
        _ => None,
    }
}

fn parse_inline(line: &str) -> Result<InlineTable> {
    match line.parse::<Value>() {
        Ok(Value::InlineTable(t)) => Ok(t),
        _ => bail!("not a one-line step: {line}"),
    }
}

/// A JSON value as a TOML value: objects become inline tables.
fn json_to_value(v: &serde_json::Value) -> Result<Value> {
    Ok(match v {
        serde_json::Value::String(s) => Value::from(s.as_str()),
        serde_json::Value::Bool(b) => Value::from(*b),
        serde_json::Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Value::from(i),
            (None, Some(f)) => Value::from(f),
            _ => bail!("the number {n} does not fit TOML"),
        },
        serde_json::Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(json_to_value(item)?);
            }
            Value::Array(array)
        }
        serde_json::Value::Object(map) => {
            let mut t = InlineTable::new();
            for (k, item) in map {
                t.insert(k, json_to_value(item)?);
            }
            Value::InlineTable(t)
        }
        serde_json::Value::Null => bail!("TOML has no null"),
    })
}

/// The mixins and fixtures under every `__mixins__/` and `__fixtures__/`
/// directory in the project, and every subflow. Lists a fixture's keys,
/// never its values: a fixture can hold credentials, and the list goes to
/// an LLM.
pub fn reusables(project_root: &Path) -> Vec<Reusable> {
    fn stem(file: &Path) -> String {
        file.file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    }
    fn toml_files(dir: &Path) -> Vec<PathBuf> {
        let Ok(files) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        files
            .flatten()
            .map(|f| f.path())
            .filter(|f| f.extension().and_then(|e| e.to_str()) == Some("toml"))
            .collect()
    }
    fn walk(dir: &Path, out: &mut Vec<Reusable>, depth: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || matches!(name.as_str(), "node_modules" | "target" | "build" | "dist")
            {
                continue;
            }
            if !path.is_dir() {
                if name.ends_with(".test.toml") {
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    let (names, problem) = match golem_parser::parse_flow(&text) {
                        Ok(flow) if flow.flow.explicit_only => (
                            var_refs(&text)
                                .into_iter()
                                .filter(|v| !flow.flow.vars.contains_key(v))
                                .collect(),
                            None,
                        ),
                        Ok(_) => continue,
                        Err(e) if declares_explicit_only(&text) => {
                            (Vec::new(), Some(format!("{e:#}")))
                        }
                        Err(_) => continue,
                    };
                    out.push(Reusable {
                        kind: ReuseKind::Subflow,
                        name: name.trim_end_matches(".test.toml").to_string(),
                        path,
                        names,
                        problem,
                    });
                }
                continue;
            }
            if name == "__mixins__" {
                for file in toml_files(&path) {
                    let text = std::fs::read_to_string(&file).unwrap_or_default();
                    out.push(Reusable {
                        kind: ReuseKind::Mixin,
                        name: stem(&file),
                        names: var_refs(&text),
                        path: file,
                        problem: None,
                    });
                }
            } else if name == "__fixtures__" {
                for file in toml_files(&path) {
                    let parsed = std::fs::read_to_string(&file)
                        .map_err(anyhow::Error::from)
                        .and_then(|t| golem_parser::fixture::parse_fixture(&t));
                    let (names, problem) = match parsed {
                        Ok(f) => (f.vars.keys().cloned().collect(), None),
                        Err(e) => (Vec::new(), Some(format!("{e:#}"))),
                    };
                    out.push(Reusable {
                        kind: ReuseKind::Fixture,
                        name: stem(&file),
                        path: file,
                        names,
                        problem,
                    });
                }
            } else if depth < 6 {
                walk(&path, out, depth + 1);
            }
        }
    }
    let mut out = Vec::new();
    walk(project_root, &mut out, 0);
    out.sort_by(|a, b| (a.kind, &a.name, &a.path).cmp(&(b.kind, &b.name, &b.path)));
    out
}

/// Whether a flow that does not parse says `explicit_only = true`: from
/// its TOML when that parses, else from a line of its text. A broken
/// subflow is still listed, with why it does not parse.
fn declares_explicit_only(text: &str) -> bool {
    match text.parse::<toml::Table>() {
        Ok(table) => table
            .get("flow")
            .and_then(|f| f.get("explicit_only"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false),
        Err(_) => text.lines().any(|line| {
            line.split('#')
                .next()
                .and_then(|l| l.split_once('='))
                .is_some_and(|(k, v)| k.trim() == "explicit_only" && v.trim() == "true")
        }),
    }
}

/// The `${var}`s a file reads, by their root name (`user` for
/// `${user.email}`), without golem's `${_…}` builtins and `fake:`
/// generators.
fn var_refs(text: &str) -> Vec<String> {
    let mut vars: Vec<String> = text
        .split("${")
        .skip(1)
        .filter_map(|rest| rest.split('}').next())
        .filter(|v| !v.starts_with('_') && !v.starts_with("fake:"))
        .filter_map(|v| v.split(['.', '[']).next())
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .collect();
    vars.sort();
    vars.dedup();
    vars
}

#[cfg(test)]
mod tests {
    use super::*;

    const INLINE: &str = r#"[flow]
name = "Login"

[[flow.apps]]
name = "app"
[[flow.apps.devices]]
os = "android:latest"

# Open the form first.
[[block]]
name = "main"
steps = [
  # Launch fresh.
  { action = "launch", app = "app", restart = true },
  { action = "tap", on_text = "Log in" },  # the header button
]

[[block]]
name = "after"
steps = [{ action = "assert_visible", on_text = "Hi" }]
"#;

    const TABLES: &str = r#"[flow]
name = "Tables"

[[block]]
name = "main"

[[block.steps]]
action = "launch"
app = "app"

# Then tap.
[[block.steps]]
action = "tap"
on_text = "Go"

[[block]]
name = "end"
steps = [{ action = "assert_visible", on_text = "Done" }]
"#;

    pub(super) fn draft_of(text: &str) -> (tempfile::TempDir, Draft) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f.test.toml");
        std::fs::write(&path, text).expect("write");
        let d = Draft::from_file(&path).expect("draft");
        (dir, d)
    }

    #[test]
    fn steps_append_to_an_inline_block_and_every_existing_byte_stays() {
        let (_dir, mut d) = draft_of(INLINE);
        d.insert_at("main", None).expect("insert");
        d.record(
            r#"{ action = "type", on_text = "Email", input = "a@b.test" }"#,
            None,
        )
        .expect("record");
        d.record(
            r#"{ action = "tap", on_text = "Submit" }"#,
            Some("Send the form"),
        )
        .expect("record");
        let want = INLINE.replace(
            "  { action = \"tap\", on_text = \"Log in\" },  # the header button\n]",
            "  { action = \"tap\", on_text = \"Log in\" },  # the header button\n  \
             { action = \"type\", on_text = \"Email\", input = \"a@b.test\" },\n  \
             # Send the form\n  { action = \"tap\", on_text = \"Submit\" },\n]",
        )
        // The next block's first step runs after the new steps now.
        .replace(
            "steps = [{ action = \"assert_visible\", on_text = \"Hi\" }]",
            "steps = [\n  # unverified\n  { action = \"assert_visible\", on_text = \"Hi\" },\n]",
        );
        assert_eq!(d.text(), want);
    }

    #[test]
    fn steps_insert_mid_block_where_the_flow_stopped() {
        let (_dir, mut d) = draft_of(INLINE);
        d.insert_at("main", Some(2)).expect("insert");
        d.record(
            r#"{ action = "assert_visible", on_text = "Welcome" }"#,
            None,
        )
        .expect("record");
        d.record(r#"{ action = "hide_keyboard" }"#, None)
            .expect("record");
        let want = INLINE.replace(
            "  { action = \"launch\", app = \"app\", restart = true },\n",
            "  { action = \"launch\", app = \"app\", restart = true },\n  \
             { action = \"assert_visible\", on_text = \"Welcome\" },\n  \
             { action = \"hide_keyboard\" },\n  # unverified\n",
        );
        assert_eq!(d.text(), want, "steps SHALL go in order at the stop point");
    }

    #[test]
    fn a_one_line_steps_array_becomes_one_step_per_line() {
        let (_dir, mut d) = draft_of(INLINE);
        d.insert_at("after", Some(1)).expect("insert");
        d.record(r#"{ action = "tap", on_text = "+" }"#, Some("Count one"))
            .expect("record");
        let want = INLINE.replace(
            "steps = [{ action = \"assert_visible\", on_text = \"Hi\" }]",
            "steps = [\n  # Count one\n  { action = \"tap\", on_text = \"+\" },\n  \
             # unverified\n  { action = \"assert_visible\", on_text = \"Hi\" },\n]",
        );
        assert_eq!(d.text(), want, "only the array's own lines SHALL change");
    }

    #[test]
    fn a_tables_block_gets_a_table_with_the_comment_above() {
        let (_dir, mut d) = draft_of(TABLES);
        d.insert_at("main", None).expect("insert");
        d.record(
            r#"{ action = "assert_visible", on_text = "Next" }"#,
            Some("Check"),
        )
        .expect("record");
        let want = TABLES.replace(
            "on_text = \"Go\"\n\n[[block]]",
            "on_text = \"Go\"\n\n# Check\n[[block.steps]]\naction = \"assert_visible\"\non_text = \"Next\"\n\n[[block]]",
        )
        // The next block's first step runs after the new step now.
        .replace(
            "steps = [{ action = \"assert_visible\", on_text = \"Done\" }]",
            "steps = [\n  # unverified\n  { action = \"assert_visible\", on_text = \"Done\" },\n]",
        );
        assert_eq!(d.text(), want);
        let flow = golem_parser::parse_flow(&d.text()).expect("parse");
        assert_eq!(flow.block[0].steps.len(), 3);
    }

    #[test]
    fn a_tables_block_takes_a_step_mid_block() {
        let (_dir, mut d) = draft_of(TABLES);
        d.insert_at("main", Some(2)).expect("insert");
        d.record(r#"{ action = "hide_keyboard" }"#, None)
            .expect("record");
        let flow = golem_parser::parse_flow(&d.text()).expect("parse");
        let actions: Vec<&str> = flow.block[0]
            .steps
            .iter()
            .map(|s| s.action.as_str())
            .collect();
        assert_eq!(actions, ["launch", "hide_keyboard", "tap"]);
        assert!(
            d.text()
                .contains("# Then tap.\n# unverified\n[[block.steps]]\naction = \"tap\""),
            "{}",
            d.text()
        );
    }

    #[test]
    fn a_new_draft_gets_a_main_block_in_the_house_form() {
        let mut d = Draft::new("Checkout", Some(("app", Some("com.acme"), "ios:latest")));
        d.record(r#"{ action = "launch", app = "app" }"#, Some("Start clean"))
            .expect("record");
        d.record(r#"{ action = "tap", on_text = "Buy" }"#, None)
            .expect("record");
        assert_eq!(
            d.text(),
            "[flow]\nname = \"Checkout\"\n\n[[flow.apps]]\nname = \"app\"\nbundle = \"com.acme\"\n\
             [[flow.apps.devices]]\nos = \"ios:latest\"\n\n[[block]]\nname = \"main\"\nsteps = [\n  \
             # Start clean\n  { action = \"launch\", app = \"app\" },\n  \
             { action = \"tap\", on_text = \"Buy\" },\n]\n"
        );
    }

    #[test]
    fn export_round_trips_the_steps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut d = Draft::new(
            "Round trip",
            Some(("app", Some("com.acme"), "android:latest")),
        );
        let lines = [
            r#"{ action = "launch", app = "app" }"#,
            r#"{ action = "type", on_label = "Email", input = "x" }"#,
            r#"{ action = "assert_visible", on_text = "Hi", auto_scroll = true }"#,
        ];
        for l in &lines[..1] {
            d.record(l, None).expect("record");
        }
        d.record(
            r#"{ action = "tap", on = { text = "OK", below = "Title" } }"#,
            None,
        )
        .expect("record");
        let out = dir.path().join("flows/r.test.toml");
        let done = d.export(&out, false, dir.path()).expect("export");
        assert_eq!(done.steps, 2);
        let flow =
            golem_parser::parse_flow(&std::fs::read_to_string(&out).expect("read")).expect("parse");
        assert_eq!(flow.block[0].steps[0].action, "launch");
        assert_eq!(
            flow.block[0].steps[1]
                .on
                .as_ref()
                .and_then(|g| g.text.as_deref()),
            Some("OK")
        );
    }

    #[test]
    fn export_refuses_a_draft_that_does_not_validate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut d = Draft::new("Bad", Some(("app", Some("com.acme"), "android:latest")));
        d.record(r#"{ action = "open_link" }"#, None)
            .expect("record");
        let err = d
            .export(&dir.path().join("b.test.toml"), false, dir.path())
            .expect_err("invalid")
            .to_string();
        assert!(err.contains("open_link requires 'url'"), "{err}");
    }

    #[test]
    fn export_takes_devices_from_golem_toml_and_returns_the_run_warnings() {
        let (dir, mut d) = draft_of(
            "[flow]\nname = \"Login\"\nseed = 7\n\n[[flow.apps]]\nname = \"app\"\n\n\
             [[block]]\nname = \"main\"\nsteps = [\n  { action = \"tap\", on_text = \"Go\" },\n]\n",
        );
        std::fs::write(
            dir.path().join("golem.toml"),
            "[[apps]]\nname = \"app\"\nbundle = \"com.acme\"\ndevices = [{ os = \"ios:latest\" }]\n",
        )
        .expect("golem.toml");
        let done = d
            .export(&dir.path().join("f.test.toml"), false, dir.path())
            .expect("golem.toml gives the app its devices");
        assert!(
            done.warnings
                .iter()
                .any(|w| w.contains("`[flow] seed` is ignored")),
            "{:?}",
            done.warnings
        );
    }

    #[test]
    fn export_will_not_replace_another_file_without_overwrite() {
        let (dir, mut d) = draft_of(INLINE);
        let other = dir.path().join("other.test.toml");
        std::fs::write(&other, "keep me").expect("write");
        let err = d
            .export(&other, false, dir.path())
            .expect_err("protected")
            .to_string();
        assert!(err.contains("overwrite = true"), "{err}");
        assert_eq!(std::fs::read_to_string(&other).expect("read"), "keep me");
        d.export(&other, true, dir.path()).expect("overwrite");
        d.export(&dir.path().join("f.test.toml"), false, dir.path())
            .expect("the source file SHALL take an export without overwrite");
    }

    #[test]
    fn an_unverified_step_carries_its_marker_and_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut d = Draft::new("U", Some(("app", Some("com.acme"), "android:latest")));
        d.record_unverified(
            r#"{ action = "tap", on_text = "Retry" }"#,
            Some("error path"),
        )
        .expect("record");
        assert!(
            d.text()
                .contains("# unverified: error path\n  { action = \"tap\", on_text = \"Retry\" },"),
            "{}",
            d.text()
        );
        let done = d
            .export(&dir.path().join("u.test.toml"), false, dir.path())
            .expect("export");
        assert_eq!(
            done.unverified,
            [r#"main:1 { action = "tap", on_text = "Retry" }"#]
        );
    }

    fn obj(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        match v {
            serde_json::Value::Object(m) => m,
            _ => panic!("not an object"),
        }
    }

    #[test]
    fn flow_set_changes_only_the_flow_fields() {
        let (_dir, mut d) = draft_of(INLINE);
        d.flow_set(&FlowSet {
            name: Some("Login, renamed".into()),
            tags: Some(vec!["smoke".into(), "auth".into()]),
            vars: Some(obj(serde_json::json!({ "email": "a@b.test" }))),
            ..FlowSet::default()
        })
        .expect("flow_set");
        let want = INLINE.replace(
            "[flow]\nname = \"Login\"\n",
            "[flow]\nname = \"Login, renamed\"\ntags = [\"smoke\", \"auth\"]\nvars = { email = \"a@b.test\" }\n",
        );
        assert_eq!(d.text(), want);
    }

    #[test]
    fn app_set_writes_a_bundle_table_that_parses_back() {
        let (_dir, mut d) = draft_of(INLINE);
        d.app_set(&obj(serde_json::json!({
            "name": "web",
            "bundle": { "ios": "com.example.app", "android": "com.example.app.android" },
        })))
        .expect("app_set");
        let flow = golem_parser::parse_flow(&d.text()).expect("parse");
        let app = flow
            .flow
            .apps
            .iter()
            .find(|a| a.name == "web")
            .expect("web");
        assert_eq!(
            app.bundle_for("android").expect("android"),
            Some("com.example.app.android"),
            "{}",
            d.text()
        );
    }

    #[test]
    fn app_set_adds_an_app_after_the_others_and_replaces_by_name() {
        let (_dir, mut d) = draft_of(INLINE);
        d.app_set(&obj(serde_json::json!({
            "name": "web",
            "bundle": "com.example.acme.web",
            "devices": [{ "os": "ios:latest", "type": "phone" }],
            "permissions": { "camera": "allow" },
        })))
        .expect("app_set");
        let want = INLINE.replace(
            "os = \"android:latest\"\n\n# Open the form first.",
            "os = \"android:latest\"\n\n[[flow.apps]]\nname = \"web\"\nbundle = \"com.example.acme.web\"\n\
             devices = [{ os = \"ios:latest\", type = \"phone\" }]\npermissions = { camera = \"allow\" }\n\n# Open the form first.",
        );
        assert_eq!(d.text(), want);
        d.app_set(&obj(
            serde_json::json!({ "name": "web", "bundle": "com.example.acme.web2" }),
        ))
        .expect("replace");
        assert!(
            d.text().contains("bundle = \"com.example.acme.web2\""),
            "{}",
            d.text()
        );
        let flow = golem_parser::parse_flow(&d.text()).expect("parse");
        assert_eq!(flow.flow.apps.len(), 2);
        assert_eq!(flow.flow.apps[1].devices.len(), 1);
    }

    #[test]
    fn block_begin_and_block_link_add_a_block_with_its_links() {
        let (_dir, mut d) = draft_of(INLINE);
        d.block_begin("retry", Some("after")).expect("begin");
        d.record(r#"{ action = "tap", on_text = "Retry" }"#, None)
            .expect("record");
        d.block_link(
            "main",
            None,
            Some(&[serde_json::json!({ "if_visible": "Error", "goto": "retry" })]),
        )
        .expect("link");
        let flow = golem_parser::parse_flow(&d.text()).expect("parse");
        assert!(golem_parser::validation::validate_flow(&flow).is_empty());
        let retry = &flow.block[2];
        assert_eq!(retry.name.as_deref(), Some("retry"));
        assert_eq!(retry.next.as_deref(), Some("after"));
        assert_eq!(retry.steps[0].on_text.as_deref(), Some("Retry"));
        assert_eq!(flow.block[0].branch[0].goto, "retry");
        assert!(
            d.text().starts_with(
                &INLINE[..INLINE
                    .find("]\n\n[[block]]\nname = \"after\"")
                    .expect("anchor")]
            ),
            "the main block's steps SHALL be untouched: {}",
            d.text()
        );
    }

    // `branches` replaces the arms, `[]` removes them, leaving it out
    // keeps them (#443).
    #[test]
    fn block_link_replaces_clears_or_keeps_the_branches() {
        let (_dir, mut d) = draft_of(INLINE);
        let arms = |d: &Draft| -> Vec<String> {
            golem_parser::parse_flow(&d.text()).expect("parse").block[0]
                .branch
                .iter()
                .map(|b| b.goto.clone())
                .collect()
        };
        let one = [serde_json::json!({ "if_visible": "Error", "goto": "after" })];
        d.block_link("main", None, Some(&one)).expect("link");
        d.block_link("main", None, Some(&one)).expect("link again");
        assert_eq!(arms(&d), ["after"], "a second link SHALL replace, not add");
        d.block_link("main", Some("after"), None).expect("keep");
        assert_eq!(arms(&d), ["after"], "no branches SHALL keep them");
        d.block_link("main", None, Some(&[])).expect("clear");
        assert!(arms(&d).is_empty(), "[] SHALL remove them: {}", d.text());
        assert!(!d.text().contains("branch"), "{}", d.text());
    }

    fn split(text: &str, at: &str) -> golem_parser::FlowFile {
        let (_dir, mut d) = draft_of(text);
        d.block_split_at(at, "tail").expect("split");
        let flow = golem_parser::parse_flow(&d.text()).expect("parse");
        assert!(
            golem_parser::validation::validate_flow(&flow).is_empty(),
            "{}",
            d.text()
        );
        flow
    }

    fn texts(b: &golem_parser::Block) -> Vec<String> {
        b.steps
            .iter()
            .map(|s| {
                s.on_text
                    .clone()
                    .or_else(|| s.app.clone())
                    .unwrap_or_default()
            })
            .collect()
    }

    #[test]
    fn block_split_moves_the_rest_to_a_new_block_right_after_it() {
        for (text, other) in [(INLINE, "after"), (TABLES, "end")] {
            // Middle.
            let flow = split(text, "main:2");
            let names: Vec<_> = flow
                .block
                .iter()
                .map(|b| b.name.clone().unwrap_or_default())
                .collect();
            assert_eq!(names, ["main", "tail", other]);
            assert_eq!(texts(&flow.block[0]), ["app"]);
            assert_eq!(flow.block[0].next.as_deref(), Some("tail"));
            assert_eq!(texts(&flow.block[1]).len(), 1);
            assert_eq!(
                flow.block[1].next, None,
                "the tail SHALL fall through as main did"
            );
            // Start: every step moves.
            let flow = split(text, "main:1");
            assert!(flow.block[0].steps.is_empty());
            assert_eq!(flow.block[1].steps.len(), 2);
            // End: an empty tail.
            let flow = split(text, "main:3");
            assert_eq!(flow.block[0].steps.len(), 2);
            assert!(flow.block[1].steps.is_empty());
        }
    }

    #[test]
    fn block_split_hands_next_and_branches_to_the_tail_and_copies_where() {
        let text = INLINE.replace(
            "name = \"main\"\nsteps",
            "name = \"main\"\nwhere = { os = \"android\" }\nnext = \"after\"\nbranch = [{ if_visible = \"Error\", goto = \"after\" }]\nsteps",
        );
        let flow = split(&text, "main:2");
        let (head, tail) = (&flow.block[0], &flow.block[1]);
        assert_eq!(head.next.as_deref(), Some("tail"));
        assert!(head.branch.is_empty());
        assert_eq!(tail.next.as_deref(), Some("after"));
        assert_eq!(tail.branch[0].goto, "after");
        assert_eq!(
            tail.r#where.as_ref().and_then(|w| w.os.as_deref()),
            Some("android")
        );
    }

    #[test]
    fn block_split_refuses_a_loop_a_name_in_use_and_a_step_past_the_end() {
        let (_dir, mut d) = draft_of(INLINE);
        assert!(d.block_split_at("main:2", "after").is_err(), "name in use");
        assert!(d.block_split_at("main:4", "tail").is_err(), "past the end");
        let looped = INLINE.replace(
            "name = \"main\"\nsteps",
            "name = \"main\"\nfor_each = \"users\"\nsteps",
        );
        let (_dir, mut d) = draft_of(&looped);
        let err = d.block_split_at("main:2", "tail").expect_err("for_each");
        assert!(format!("{err:#}").contains("for_each"), "{err:#}");
        for (key, value) in [("run_flow", "\"other.test.toml\""), ("save_to", "\"out\"")] {
            let text = INLINE.replace(
                "name = \"main\"\nsteps",
                &format!("name = \"main\"\n{key} = {value}\nsteps"),
            );
            let (_dir, mut d) = draft_of(&text);
            let before = d.text();
            let err = d.block_split_at("main:2", "tail").expect_err(key);
            assert!(format!("{err:#}").contains(key), "{err:#}");
            assert_eq!(d.text(), before, "a refused split SHALL change nothing");
        }
    }

    #[test]
    fn block_link_refuses_a_bad_branch_but_not_a_goto_to_a_later_block() {
        let (_dir, mut d) = draft_of(INLINE);
        for (branch, says) in [
            (
                serde_json::json!({ "if_var": "n", "goto": "after" }),
                "if_var without a comparison",
            ),
            (
                serde_json::json!({ "if_visible": "A", "if_var": "n", "equals": "1", "goto": "after" }),
                "more than one condition",
            ),
            (
                serde_json::json!({ "if_visibel": "A", "goto": "after" }),
                "would not parse",
            ),
        ] {
            let err = d.block_link("main", None, Some(&[branch])).expect_err(says);
            assert!(format!("{err:#}").contains(says), "{err:#}");
            assert_eq!(d.text(), INLINE);
        }
        d.block_link(
            "main",
            None,
            Some(&[serde_json::json!({ "if_visible": "Error", "goto": "retry" })]),
        )
        .expect("retry comes later");
    }

    #[test]
    fn teardown_add_creates_a_teardown_at_the_end() {
        let (_dir, mut d) = draft_of(INLINE);
        d.teardown_add(
            r#"{ action = "stop", app = "app" }"#,
            Some("Leave it closed"),
        )
        .expect("teardown");
        assert_eq!(
            d.text(),
            format!("{INLINE}\n[[teardown]]\nsteps = [\n  # Leave it closed\n  {{ action = \"stop\", app = \"app\" }},\n]\n")
        );
        d.teardown_add(r#"{ action = "screenshot" }"#, None)
            .expect("second");
        let flow = golem_parser::parse_flow(&d.text()).expect("parse");
        assert_eq!(flow.teardown[0].steps.len(), 2);
    }

    #[test]
    fn data_add_appends_a_row() {
        let (_dir, mut d) = draft_of(INLINE);
        d.data_add(&obj(serde_json::json!({ "email": "a@b.test", "age": 30 })))
            .expect("data");
        assert_eq!(
            d.text(),
            format!("{INLINE}\n[[data]]\nage = \"30\"\nemail = \"a@b.test\"\n")
        );
        let flow = golem_parser::parse_flow(&d.text()).expect("parse");
        assert_eq!(flow.data[0].get("age").map(String::as_str), Some("30"));
    }

    #[test]
    fn reusables_lists_mixins_fixture_keys_and_subflows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let e2e = dir.path().join("e2e");
        std::fs::create_dir_all(e2e.join("__mixins__")).expect("mkdir");
        std::fs::create_dir_all(e2e.join("__fixtures__")).expect("mkdir");
        std::fs::create_dir_all(e2e.join("subflows")).expect("mkdir");
        std::fs::write(
            e2e.join("__mixins__/login.toml"),
            "[[step]]\naction = \"type\"\non_text = \"${field}\"\ninput = \"${user.email}\"\n[[step]]\naction = \"assert_visible\"\non_text = \"${_device} ${fake:name}\"\n",
        )
        .expect("mixin");
        std::fs::write(
            e2e.join("__fixtures__/qa.toml"),
            "[vars]\nusername = \"qa\"\npassword = \"s3cret\"\n",
        )
        .expect("fixture");
        std::fs::write(e2e.join("__fixtures__/photo.png"), "png").expect("media");
        std::fs::write(e2e.join("__fixtures__/broken.toml"), "vars = 3").expect("broken");
        std::fs::write(
            e2e.join("subflows/sign_in.test.toml"),
            "[flow]\nname = \"s\"\nexplicit_only = true\n[flow.vars]\nurl = \"x\"\n\n[[block]]\nname = \"b\"\nsteps = [{ action = \"type\", on_text = \"${url}\", input = \"${who}\" }]\n",
        )
        .expect("subflow");
        std::fs::write(
            e2e.join("login.test.toml"),
            "[flow]\nname = \"l\"\n\n[[block]]\nname = \"b\"\nsteps = [{ action = \"tap\", on_text = \"Go\" }]\n",
        )
        .expect("flow");
        let found = reusables(dir.path());
        let summary: Vec<(ReuseKind, &str, Vec<&str>, bool)> = found
            .iter()
            .map(|r| {
                (
                    r.kind,
                    r.name.as_str(),
                    r.names.iter().map(String::as_str).collect(),
                    r.problem.is_some(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (ReuseKind::Mixin, "login", vec!["field", "user"], false),
                (ReuseKind::Fixture, "broken", vec![], true),
                (
                    ReuseKind::Fixture,
                    "qa",
                    vec!["username", "password"],
                    false
                ),
                (ReuseKind::Subflow, "sign_in", vec!["who"], false),
            ]
        );
        assert!(
            !format!("{found:?}").contains("s3cret"),
            "a fixture's values SHALL NOT be listed"
        );
    }
    #[test]
    fn reusables_lists_a_broken_explicit_only_flow_with_why() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |name: &str, text: &str| {
            std::fs::write(dir.path().join(name), text).expect("write");
        };
        // Valid TOML, but no flow: a block with no name.
        write(
            "not_a_flow.test.toml",
            "[flow]\nname = \"a\"\nexplicit_only = true\n\n[[block]]\nsteps = 3\n",
        );
        write(
            "bad_toml.test.toml",
            "[flow]\nname = \"b\"\nexplicit_only = true # a subflow\nsteps = [\n",
        );
        write("broken_run.test.toml", "[flow]\nname = \"c\"\nsteps = [\n");
        let found = reusables(dir.path());
        let summary: Vec<(ReuseKind, &str, bool)> = found
            .iter()
            .map(|r| (r.kind, r.name.as_str(), r.problem.is_some()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (ReuseKind::Subflow, "bad_toml", true),
                (ReuseKind::Subflow, "not_a_flow", true),
            ],
            "a broken flow SHALL be listed only when it says explicit_only = true"
        );
    }

    #[test]
    fn a_draft_built_with_every_tool_validates_and_parses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut d = Draft::new("All", Some(("app", Some("com.acme"), "android:latest")));
        d.flow_set(&FlowSet {
            tags: Some(vec!["smoke".into()]),
            vars: Some(obj(serde_json::json!({ "who": "Ada" }))),
            start: Some("main".into()),
            ..FlowSet::default()
        })
        .expect("flow");
        d.app_set(&obj(serde_json::json!({ "name": "other", "bundle": "com.other", "devices": [{ "os": "ios:latest" }] })))
            .expect("app");
        d.block_begin("main", Some("done")).expect("main");
        d.record(r#"{ action = "launch", app = "app" }"#, None)
            .expect("launch");
        d.record_unverified(
            r#"{ action = "tap", on_text = "Maybe" }"#,
            Some("error path"),
        )
        .expect("unverified");
        d.block_begin("done", None).expect("done");
        d.record(
            r#"{ action = "assert_visible", on_text = "Hi ${who}" }"#,
            None,
        )
        .expect("assert");
        d.block_link(
            "main",
            None,
            Some(&[serde_json::json!({ "if_not_visible": "Home", "goto": "done" })]),
        )
        .expect("link");
        d.teardown_add(r#"{ action = "stop", app = "app" }"#, None)
            .expect("teardown");
        d.data_add(&obj(serde_json::json!({ "who": "Bob" })))
            .expect("data");
        let out = dir.path().join("all.test.toml");
        let done = d.export(&out, false, dir.path()).expect("export");
        assert_eq!(done.unverified.len(), 1);
        let flow =
            golem_parser::parse_flow(&std::fs::read_to_string(&out).expect("read")).expect("parse");
        assert_eq!(flow.flow.apps.len(), 2);
        assert_eq!(flow.block.len(), 2);
        assert_eq!(flow.teardown.len(), 1);
        assert_eq!(flow.data.len(), 1);
    }
}
