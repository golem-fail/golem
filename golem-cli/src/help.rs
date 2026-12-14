//! The MCP `help` tool: the docs parts in `docs/src`, by topic and item.
//!
//! A topic is one docs page. An item is a part of it, named by the last
//! part of its address (`tap`), its path (`interaction/tap`) or, for an
//! action, any name in its heading (`get_http`). A part with parts below
//! it answers with its own text and a list of those parts, not their text:
//! the LLM asks for the one it needs.

pub struct HelpPart {
    /// e.g. `actions-reference/interaction/tap`.
    pub address: &'static str,
    /// The page file, e.g. `actions-reference.md`.
    pub page: &'static str,
    /// The anchor of the part's first heading in its page.
    pub anchor: &'static str,
    /// The file `text` comes from, relative to `docs/`: the part, or its
    /// `.llm.md` file. Only `docs/mcp-context.md`'s test reads it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub source: &'static str,
    pub text: &'static str,
}

include!(concat!(env!("OUT_DIR"), "/help_parts.rs"));

/// (topic, page, what it covers).
const TOPICS: &[(&str, &str, &str)] = &[
    (
        "setup",
        "setup",
        "a new project in order: golem.toml, install script, first flow, first-launch prompts",
    ),
    (
        "act",
        "actions-reference",
        "the step notation and every action, in groups",
    ),
    (
        "selectors",
        "selectors",
        "how a step finds its element: text, label, anchors, traits",
    ),
    (
        "flow",
        "test-structure",
        "the .test.toml file: blocks, branches, steps, vars, data, teardown, devices",
    ),
    (
        "install",
        "app-install",
        "the app install script: its arguments, install_script forms, templates (golem install-script --print)",
    ),
    (
        "fake",
        "fake-data",
        "fake data such as ${fake:email}, person, address, credit_card",
    ),
    (
        "codes",
        "error-codes",
        "failure codes such as EF404: what each means and its fix",
    ),
];

/// Whether the user's policy denies an action.
pub type Denied = Box<dyn Fn(&str) -> bool>;

thread_local! {
    /// Actions the user's policy denies, while [`help_without`] answers.
    static HIDDEN: std::cell::RefCell<Option<Denied>> = const { std::cell::RefCell::new(None) };
}

/// Whether the part is an action that the user's policy denies: each name
/// in its heading is denied.
fn hidden(p: &HelpPart) -> bool {
    let names = heading_names(p.text);
    !names.is_empty()
        && HIDDEN.with(|h| {
            h.borrow()
                .as_ref()
                .is_some_and(|denied| names.iter().all(|n| denied(n)))
        })
}

/// [`help`], as if the actions `denied` names did not exist: no list shows
/// them, and asking for one answers why there is none.
pub fn help_without(
    topic: Option<&str>,
    item: Option<&str>,
    denied: Denied,
) -> Result<String, String> {
    HIDDEN.with(|h| *h.borrow_mut() = Some(denied));
    let answer = help(topic, item);
    HIDDEN.with(|h| *h.borrow_mut() = None);
    answer
}

/// The answer to `help(topic, item)`, or why there is none.
pub fn help(topic: Option<&str>, item: Option<&str>) -> Result<String, String> {
    let Some(topic) = topic else {
        return Ok(index());
    };
    let Some((topic, page, _)) = TOPICS
        .iter()
        .find(|(t, p, _)| norm(t) == norm(topic) || norm(p) == norm(topic))
    else {
        return Err(format!("no topic {topic:?}.\n{}", index()));
    };
    let Some(item) = item else {
        return Ok(render(page));
    };
    if *topic == "codes" {
        if let Some(code) = failure_code(item) {
            return Ok(code);
        }
    }
    let address = resolve(topic, page, item)?;
    if part(address).is_some_and(hidden) {
        return Err(format!(
            "{item}: denied by the user's policy (golem mcp-config)"
        ));
    }
    Ok(render(address))
}

fn index() -> String {
    let mut out = String::from(
        "help(topic) lists a topic's items; help(topic, item) gives one item.\n\nTopics:\n",
    );
    for (topic, _, about) in TOPICS {
        out.push_str(&format!("- {topic}: {about}\n"));
    }
    out.push_str(&format!("- {SESSION_OPEN}: {SESSION_OPEN_ABOUT}\n"));
    out
}

/// The topic read from the project, not from the docs.
pub const SESSION_OPEN: &str = "session_open";
const SESSION_OPEN_ABOUT: &str =
    "this project's apps and profiles, and session_open's options; with a flow path, that flow's apps";

/// Whether `topic` asks for [`session_open`].
pub fn is_session_open(topic: &str) -> bool {
    norm(topic) == norm(SESSION_OPEN)
}

const SESSION_OPEN_OPTIONS: &str = "\
app picks one (bundle: an app not listed); profile picks its entry, by default the one with no profile.
install: \"auto\" (default) installs a missing app; \"always\" rebuilds a build older than the working tree; \"never\" uses the device as it is. A build can take minutes.
os, type, device pick the device; boot = false uses only a running one.
flow runs a .test.toml first, as golem run does, and opens where it stops. Its apps come from the flow; profile applies to them.
  stop_at: stop before block or block:step. run = false: setup only. break_on_failure: open at a failed step.
  teardown = false: never run its [[teardown]], which otherwise runs at session_close.
vars, seed: as golem run --var and --seed; act resolves ${name}.
idle_timeout_s: idle seconds before the session ends (default 1800).
help(\"session_open\", \"<flow path>\") lists a flow's apps and profiles.
";

/// `help("session_open")`: the apps and profiles in `project_root`'s
/// golem.toml, read on each call, then session_open's options. With
/// `flow`, the apps and profiles of that flow, merged with golem.toml.
/// A relative `flow` is found from `cwd`, as session_open finds it.
pub fn session_open(
    project_root: &std::path::Path,
    cwd: &std::path::Path,
    flow: Option<&str>,
) -> Result<String, String> {
    use golem_orchestrator::{plan, project::ProjectConfig};
    let (project, toml) = ProjectConfig::load_from(project_root).map_err(|e| format!("{e:#}"))?;
    let Some(flow) = flow else {
        let mut out = match &toml {
            Some(path) if !project.apps.is_empty() => format!(
                "apps in {}:\n{}",
                path.display(),
                app_table(&plan::summarize_apps(None, &[], &project.apps))
            ),
            Some(path) => format!("{} has no [[apps]]: give bundle.\n", path.display()),
            None => format!(
                "no golem.toml in or above {}: give bundle, or project.\n",
                project_root.display()
            ),
        };
        out.push_str(SESSION_OPEN_OPTIONS);
        return Ok(out);
    };
    let path = cwd.join(flow);
    if !path.is_file() {
        return Err(format!(
            "no flow file {flow}: help(\"session_open\", item) takes a flow path; help(\"session_open\") has the options"
        ));
    }
    let apps = plan::flow_app_summaries(&path, &project.apps).map_err(|e| format!("{e:#}"))?;
    if apps.is_empty() {
        return Ok(format!("{flow} has no [[flow.apps]].\n"));
    }
    Ok(format!(
        "apps in {flow}, with golem.toml:\n{}profile picks each app's entry; an app without that profile uses its entry with no profile.\n",
        app_table(&apps)
    ))
}

/// One line per app: name, platforms, install script, profiles.
fn app_table(apps: &[golem_orchestrator::plan::AppSummary]) -> String {
    let platforms = |p: &[&str]| {
        if p.is_empty() {
            "-".to_string()
        } else {
            p.join("+")
        }
    };
    let rows: Vec<[String; 4]> = apps
        .iter()
        .map(|a| {
            let install = match a.install_script.as_slice() {
                [] => "no install_script".to_string(),
                s if s == a.platforms.as_slice() => "install_script".to_string(),
                s => format!("install_script ({})", platforms(s)),
            };
            let profiles = match (a.profiles.is_empty(), a.default) {
                (true, _) => String::new(),
                (false, true) => format!("profiles: {}", a.profile_list()),
                (false, false) => format!("profiles: {} (no default)", a.profile_list()),
            };
            [a.name.clone(), platforms(&a.platforms), install, profiles]
        })
        .collect();
    let width = |i: usize| rows.iter().map(|r| r[i].len()).max().unwrap_or(0);
    let (w0, w1, w2) = (width(0), width(1), width(2));
    rows.iter()
        .map(|r| {
            format!("  {:w0$}  {:w1$}  {:w2$}  {}", r[0], r[1], r[2], r[3])
                .trim_end()
                .to_string()
                + "\n"
        })
        .collect()
}

/// `get_http` and `get-http`, `Tap` and `tap`, are the same name.
fn norm(s: &str) -> String {
    s.trim().to_lowercase().replace('_', "-")
}

fn part(address: &str) -> Option<&'static HelpPart> {
    HELP_PARTS.iter().find(|p| p.address == address)
}

fn topic_of(address: &str) -> Option<&'static str> {
    let page = address.split('/').next()?;
    TOPICS
        .iter()
        .find(|(_, p, _)| *p == page)
        .map(|(t, _, _)| *t)
}

/// The parts directly below `address`.
fn children(address: &str) -> impl Iterator<Item = &'static HelpPart> + '_ {
    HELP_PARTS.iter().filter(move |p| {
        p.address
            .strip_prefix(address)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|rest| !rest.contains('/'))
            && !hidden(p)
    })
}

fn last(address: &str) -> &str {
    address.rsplit('/').next().unwrap_or(address)
}

/// The names in an action heading: `get_http`, `post_http` … in
/// "### `get_http`, `post_http` — HTTP requests".
fn heading_names(text: &str) -> Vec<String> {
    let Some(heading) = text.lines().next().and_then(|l| l.strip_prefix("### `")) else {
        return Vec::new();
    };
    let names = heading.split(" — ").next().unwrap_or(heading);
    format!("`{names}")
        .split('`')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, n)| n.to_string())
        .collect()
}

fn resolve(topic: &str, page: &str, item: &str) -> Result<&'static str, String> {
    let want = norm(item);
    let under: Vec<&HelpPart> = HELP_PARTS
        .iter()
        .filter(|p| p.address.starts_with(&format!("{page}/")))
        .collect();
    let by = |f: &dyn Fn(&HelpPart) -> bool| -> Vec<&'static str> {
        under.iter().filter(|p| f(p)).map(|p| p.address).collect()
    };
    for found in [
        by(&|p| norm(&p.address[page.len() + 1..]) == want),
        by(&|p| norm(last(p.address)) == want),
        by(&|p| heading_names(p.text).iter().any(|n| norm(n) == want)),
    ] {
        match found.as_slice() {
            [] => continue,
            [one] => return Ok(one),
            several => {
                let names: Vec<String> = several
                    .iter()
                    .map(|a| a[page.len() + 1..].to_string())
                    .collect();
                return Err(format!(
                    "{item:?} matches several items in {topic}: {}",
                    names.join(", ")
                ));
            }
        }
    }
    Err(format!(
        "no item {item:?} in {topic}; help(\"{topic}\") lists them"
    ))
}

/// The name that `help(topic, item)` takes for `address`: its last part,
/// or its path when another part shares that last part.
fn item_name(address: &str) -> String {
    let page = address.split('/').next().unwrap_or_default();
    let rest = address.get(page.len() + 1..).unwrap_or_default();
    let shared = HELP_PARTS
        .iter()
        .filter(|p| p.address.starts_with(&format!("{page}/")) && last(p.address) == last(address))
        .count();
    if shared > 1 {
        rest.to_string()
    } else {
        last(address).to_string()
    }
}

fn render(address: &str) -> String {
    let Some(p) = part(address) else {
        return String::new();
    };
    let mut out = clean(p.text, p.page);
    let below: Vec<&HelpPart> = children(address).collect();
    if !below.is_empty() {
        let topic = topic_of(address).unwrap_or_default();
        out.push_str(&format!("\n\nItems (help(\"{topic}\", item)):\n"));
        for c in below {
            let about = summary(c);
            if about.is_empty() {
                out.push_str(&format!("- {}\n", item_name(c.address)));
            } else {
                out.push_str(&format!("- {}: {about}\n", item_name(c.address)));
            }
        }
    }
    out.trim_end().to_string() + "\n"
}

/// How many names the item list under `address` shows on its items'
/// lines: one per part below each item, or each name its heading gives.
#[cfg(test)]
fn nested_names(address: &str) -> usize {
    children(address)
        .filter(|c| !collapsed(c.text))
        .map(|c| listed_names(c.address))
        .sum()
}

/// How many names a list of the parts below `address` gives: one per
/// part, or each name its heading gives.
#[cfg(test)]
fn listed_names(address: &str) -> usize {
    children(address)
        .map(|c| heading_names(c.text).len().max(1))
        .sum()
}

/// One line for a part in a list: its heading's summary, and for a part
/// with parts below it, their names. Empty when the heading only repeats
/// the item's name, which the list already shows.
fn summary(p: &HelpPart) -> String {
    let heading = p
        .text
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches('#')
        .trim();
    let about = match (summary_line(p.text), first_sentence(p.text)) {
        (Some(s), _) => s.to_string(),
        (None, Some(s))
            if s.len() <= 70 && p.address.contains('/') && children(p.address).next().is_some() =>
        {
            s
        }
        _ => heading
            .split_once(" — ")
            .map_or(heading, |(_, s)| s)
            .replace('`', ""),
    };
    let names: Vec<String> = children(p.address)
        .map(|c| {
            let names = heading_names(c.text);
            if names.is_empty() {
                last(c.address).to_string()
            } else {
                names.join(", ")
            }
        })
        .collect();
    let letters = |s: &str| -> String {
        s.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let about = if letters(&about) == letters(last(p.address)) {
        String::new()
    } else {
        about
    };
    if collapsed(p.text) && !names.is_empty() {
        return format!(
            "{about} — {} items: help(\"{}\", \"{}\") lists them; read it first",
            children(p.address).count(),
            topic_of(p.address).unwrap_or_default(),
            item_name(p.address)
        );
    }
    match (about.is_empty(), names.is_empty()) {
        (_, true) => about,
        (true, false) => names.join(", "),
        (false, false) => format!("{about} — {}", names.join(", ")),
    }
}

/// A group marked `<!-- collapsed -->`: its parent's list gives its
/// summary and how to open it, not the names below it. For a group that
/// few flows need, or whose own text each of its items depends on.
fn collapsed(text: &str) -> bool {
    text.lines().any(|l| l.trim() == "<!-- collapsed -->")
}

/// A part's `<!-- summary: … -->` line: its line in a list, for a part
/// whose heading says no more than its name. A comment, so the docs page
/// does not show it and its heading and anchor stay.
fn summary_line(text: &str) -> Option<&str> {
    text.lines().find_map(|l| {
        l.trim()
            .strip_prefix("<!-- summary:")
            .and_then(|l| l.strip_suffix("-->"))
            .map(str::trim)
    })
}

/// The first sentence of a part's prose, after its heading.
fn first_sentence(text: &str) -> Option<String> {
    let line = text
        .lines()
        .skip(1)
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("<!--"))?;
    if line.starts_with(['|', '`', '#', '<', '-', '*', '{']) {
        return None;
    }
    let end = line.find(". ").map_or(line.len(), |i| i + 1);
    Some(line[..end].trim_end_matches('.').to_string())
}

/// A part as the LLM reads it: no comments or page navigation, and each
/// link to another part as the help call that fetches it.
fn clean(text: &str, page: &str) -> String {
    let mut no_comments = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        no_comments.push_str(&rest[..start]);
        rest = rest[start..]
            .find("-->")
            .map_or("", |end| &rest[start + end + 3..]);
    }
    no_comments.push_str(rest);

    let mut out = String::new();
    let mut fence = false;
    let mut blank = 0;
    for line in no_comments.lines() {
        if line.trim_start().starts_with("```") {
            fence = !fence;
        }
        let tagline = line.len() > 2
            && line.starts_with('*')
            && line.ends_with('*')
            && !line.starts_with("**");
        if !fence && (line.starts_with("← ") || tagline) {
            continue;
        }
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(&if fence {
            line.to_string()
        } else {
            rewrite_links(line, page)
        });
        out.push('\n');
    }
    out.trim().to_string()
}

/// `[label](target)` → `label (help("topic", "item"))` for a target that
/// is a part; `label (url)` for a web link; else `label`. Text in
/// backticks stays as it is.
fn rewrite_links(line: &str, page: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    loop {
        let tick = rest.find('`');
        let open = rest.find('[');
        match (tick, open) {
            (Some(t), o) if o.is_none_or(|o| t < o) => {
                let close = rest[t + 1..].find('`').map_or(rest.len(), |c| t + 2 + c);
                out.push_str(&rest[..close]);
                rest = &rest[close..];
            }
            (_, Some(o)) => {
                let link = rest[o..].find("](").and_then(|m| {
                    let label = &rest[o + 1..o + m];
                    let after = &rest[o + m + 2..];
                    after
                        .find(')')
                        .map(|e| (label, &after[..e], o + m + 2 + e + 1))
                });
                match link {
                    Some((label, target, end)) if !label.contains('[') => {
                        out.push_str(&rest[..o]);
                        out.push_str(&link_text(label, target, page));
                        rest = &rest[end..];
                    }
                    _ => {
                        out.push_str(&rest[..=o]);
                        rest = &rest[o + 1..];
                    }
                }
            }
            _ => {
                out.push_str(rest);
                return out;
            }
        }
    }
}

fn link_text(label: &str, target: &str, page: &str) -> String {
    if target.contains("://") {
        return format!("{label} ({target})");
    }
    let (file, anchor) = target.split_once('#').unwrap_or((target, ""));
    let file = if file.is_empty() { page } else { file };
    let found = HELP_PARTS.iter().find(|p| {
        p.page == file
            && if anchor.is_empty() {
                !p.address.contains('/')
            } else {
                p.anchor == anchor
            }
    });
    match found {
        Some(p) => {
            let topic = topic_of(p.address).unwrap_or_default();
            if p.address.contains('/') {
                format!("{label} (help(\"{topic}\", \"{}\"))", item_name(p.address))
            } else {
                format!("{label} (help(\"{topic}\"))")
            }
        }
        None => label.to_string(),
    }
}

/// `EF404`, `WF404` or `F404`: its meaning and fix.
fn failure_code(item: &str) -> Option<String> {
    let want = item.trim().to_uppercase();
    let fragment = match want.len() {
        5 if want.starts_with(['E', 'W']) => &want[1..],
        _ => want.as_str(),
    };
    golem_events::FailureCode::ALL
        .iter()
        .find(|c| c.fragment() == fragment)
        .map(|c| {
            format!(
                "E{fragment} (W{fragment} as a warning): {}\nFix: {}\n",
                c.meaning(),
                c.fix()
            )
        })
}

/// The Help section of `docs/mcp-context.md`: each help call with its
/// answer, its size and the part it serves.
#[cfg(test)]
pub fn context_section() -> String {
    let mut out = String::from(
        "## Help\n\nEach call that `help` answers, folded, with the answer as the LLM gets it \
         and the part in `docs/src` that it serves: the part, or the `.llm.md` file that \
         replaces it for the LLM. An item with items of its own answers its text, then a list \
         of them that `help` builds from their headings (+ items, counted; sub-items are the \
         names on those items' lines). Sizes are in characters.\n\n`help()`:\n\n```text\n",
    );
    out.push_str(&index());
    out.push_str("```\n");
    for (topic, page, _) in TOPICS {
        out.push_str(&format!("\n### {topic}\n\n"));
        if let Some(p) = part(page) {
            out.push_str(&answer_block(topic, p));
        }
    }
    out
}

/// One help answer for `docs/mcp-context.md`: folded, with the answers
/// of the parts below it folded inside.
#[cfg(test)]
fn answer_block(topic: &str, p: &HelpPart) -> String {
    let call = if p.address.contains('/') {
        format!("help(\"{topic}\", \"{}\")", item_name(p.address))
    } else {
        format!("help(\"{topic}\")")
    };
    let heading = p
        .text
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches('#')
        .trim()
        .replace('`', "")
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    let items = match (children(p.address).count(), nested_names(p.address)) {
        (0, _) => String::new(),
        (n, 0) => format!(" · + {}", count(n, "item")),
        (n, m) => format!(" · + {}, {}", count(n, "item"), count(m, "sub-item")),
    };
    let answer = render(p.address);
    // A fence longer than any run of backticks in the answer, so its own
    // code blocks stay inside.
    let longest = answer
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(longest.max(2) + 1);
    let llm = if p.source.ends_with(".llm.md") {
        " (LLM text)"
    } else {
        ""
    };
    let mut out = format!(
        "<details><summary><code>{call}</code> · {heading} · {} chars{items}</summary>\n\n\
         Source: [{}]({}){llm}\n\n{fence}text\n{answer}{fence}\n\n",
        answer.chars().count(),
        p.source,
        p.source,
    );
    for c in children(p.address) {
        out.push_str(&answer_block(topic, c));
    }
    out.push_str("</details>\n\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every answer stays small enough to read in one go.
    const BUDGET: usize = 7_000;

    #[test]
    fn every_part_answers_within_the_budget() {
        for p in HELP_PARTS {
            let topic = topic_of(p.address).expect("a topic for every page");
            let answer = match p.address.split_once('/') {
                Some(_) => help(Some(topic), Some(&item_name(p.address))),
                None => help(Some(topic), None),
            }
            .unwrap_or_else(|e| panic!("{}: {e}", p.address));
            assert_eq!(
                answer,
                render(p.address),
                "{} resolves to another part",
                p.address
            );
            assert!(
                answer.len() <= BUDGET,
                "{}: {} chars, over {BUDGET}",
                p.address,
                answer.len()
            );
        }
    }

    #[test]
    fn no_answer_keeps_a_comment_or_a_page_link() {
        for p in HELP_PARTS {
            let answer = render(p.address);
            assert!(!answer.contains("<!--"), "{}", p.address);
            let mut fence = false;
            for line in answer.lines() {
                if line.trim_start().starts_with("```") {
                    fence = !fence;
                }
                let prose: String = line.split('`').step_by(2).collect();
                assert!(fence || !prose.contains("]("), "{}: {line}", p.address);
            }
        }
    }

    #[test]
    fn the_index_lists_every_topic() {
        let index = help(None, None).expect("index");
        for (topic, _, _) in TOPICS {
            assert!(index.contains(&format!("- {topic}: ")), "{index}");
        }
    }

    #[test]
    fn an_item_is_found_by_its_name_its_path_or_an_action_name() {
        let tap = help(Some("act"), Some("tap")).expect("tap");
        assert!(tap.starts_with("### `tap`"), "{tap}");
        assert_eq!(help(Some("act"), Some("interaction/tap")), Ok(tap.clone()));
        assert_eq!(help(Some("act"), Some("TAP")), Ok(tap));
        let http = help(Some("act"), Some("post_http")).expect("post_http");
        assert!(http.contains("`get_http`"), "{http}");
        assert!(help(Some("act"), Some("explode")).is_err());
        assert!(help(Some("nope"), None).is_err());
    }

    #[test]
    fn every_action_has_an_item() {
        for action in golem_parser::validation::known_actions() {
            assert!(
                help(Some("act"), Some(action)).is_ok(),
                "no item for {action}"
            );
        }
    }

    #[test]
    fn a_group_lists_its_items_not_their_text() {
        let browser = help(Some("act"), Some("browser")).expect("browser");
        assert!(
            browser.contains("- browse_navigate: Load a URL"),
            "{browser}"
        );
        assert!(!browser.contains("### `browse_navigate`"), "{browser}");
        let act = help(Some("act"), None).expect("act");
        assert!(act.contains("- interaction: "), "{act}");
        assert!(act.contains("tap, double_tap"), "{act}");
    }

    #[test]
    fn an_item_listed_by_its_bare_heading_has_a_summary_line() {
        let bare: Vec<&str> = HELP_PARTS
            .iter()
            .filter(|p| p.address.contains('/') && summary_line(p.text).is_none())
            .filter(|p| heading_names(p.text).is_empty())
            .filter(|p| {
                let heading = p.text.lines().next().unwrap_or_default();
                let from_sentence = children(p.address).next().is_some()
                    && first_sentence(p.text).is_some_and(|s| s.len() <= 70);
                !from_sentence && !heading.contains(" — ")
            })
            .map(|p| p.address)
            .collect();
        assert!(
            bare.is_empty(),
            "these items list as their heading alone; add a `<!-- summary: … -->` line under it:\n{}",
            bare.join("\n")
        );
    }

    #[test]
    fn an_action_group_with_its_own_rules_is_collapsed() {
        // help("act") lists an expanded group's actions, so an agent goes
        // straight to them and never reads the group's own text.
        let long: Vec<&str> = HELP_PARTS
            .iter()
            .filter(|p| p.address.starts_with("actions-reference/"))
            .filter(|p| children(p.address).next().is_some() && !collapsed(p.text))
            .filter(|p| {
                let own = clean(p.text, p.page);
                own.lines()
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join(" ")
                    .trim()
                    .len()
                    > 120
            })
            .map(|p| p.address)
            .collect();
        assert!(
            long.is_empty(),
            "these action groups have text that help(\"act\") does not show; mark them \
             `<!-- collapsed -->`, or move the text into their actions:\n{}",
            long.join("\n")
        );
    }

    #[test]
    fn a_collapsed_group_lists_as_its_summary_and_how_to_open_it() {
        let act = help(Some("act"), None).expect("act");
        assert!(
            act.contains("- browser: Drive a host browser, for web state that the app depends on — 20 items: help(\"act\", \"browser\") lists them; read it first\n"),
            "{act}"
        );
        assert!(!act.contains("browse_tap"), "{act}");
        let browser = help(Some("act"), Some("browser")).expect("browser");
        assert!(browser.contains("- browse_tap: "), "{browser}");
    }

    #[test]
    fn a_list_drops_a_summary_that_only_repeats_the_name() {
        let part = |text| HelpPart {
            address: "selectors/two-syntaxes",
            page: "selectors.md",
            anchor: "two-syntaxes",
            source: "selectors/10-two-syntaxes.md",
            text,
        };
        assert_eq!(summary(&part("## Two syntaxes\n\nFlat or grouped.\n")), "");
        assert_eq!(
            summary(&part(
                "## Two syntaxes\n<!-- summary: Flat or grouped keys -->\n"
            )),
            "Flat or grouped keys"
        );
        let codes = help(Some("codes"), None).expect("codes");
        assert!(
            codes.ends_with("- registry: Every code with its meaning and fix\n"),
            "{codes}"
        );
    }
    #[test]
    fn a_link_to_a_part_becomes_the_help_call() {
        let line = rewrite_links(
            "see [Branching](test-structure.md#branching) and [`tap`](#tap--tap-an-element) or [x](https://a.b), not `[y](z.md)`",
            "actions-reference.md",
        );
        assert_eq!(
            line,
            "see Branching (help(\"flow\", \"branching\")) and `tap` (help(\"act\", \"tap\")) or x (https://a.b), not `[y](z.md)`"
        );
        assert_eq!(
            rewrite_links("[README](../README.md)", "selectors.md"),
            "README"
        );
    }

    #[test]
    fn a_failure_code_answers_with_its_meaning_and_fix() {
        let f404 = help(Some("codes"), Some("ef404")).expect("EF404");
        assert!(f404.starts_with("EF404 (WF404 as a warning): "), "{f404}");
        assert!(f404.contains("\nFix: "), "{f404}");
        assert_eq!(help(Some("codes"), Some("F404")), Ok(f404));
        assert!(help(Some("codes"), Some("registry")).is_ok());
    }

    #[test]
    fn a_denied_action_is_in_no_list_and_has_no_answer() {
        let denied = || Box::new(|a: &str| a == "bash") as Denied;
        let act = help_without(Some("act"), None, denied()).expect("act");
        assert!(!act.contains("bash"), "{act}");
        assert!(act.contains("run"), "{act}");
        let external = help_without(Some("act"), Some("external"), denied()).expect("external");
        assert!(!external.contains("- bash"), "{external}");
        let err = help_without(Some("act"), Some("bash"), denied()).expect_err("denied");
        assert!(err.contains("denied by the user's policy"), "{err}");
        assert!(
            help(Some("act"), Some("bash")).is_ok(),
            "without a policy, every action SHALL answer"
        );
    }

    const PROJECT: &str = r#"
[[apps]]
name = "app"
bundle = "com.example.app"
install_script = "scripts/install.sh"

[[apps]]
name = "app"
profile = "eas"
bundle = "com.example.app"
install_script = "scripts/eas.sh"

[[apps]]
name = "web"
bundle = { ios = "com.example.web" }
"#;

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("golem.toml"), PROJECT).expect("write golem.toml");
        dir
    }

    #[test]
    fn session_open_help_lists_the_project_apps_then_the_options() {
        let dir = project();
        let answer = session_open(dir.path(), dir.path(), None).expect("answer");
        let toml = dir
            .path()
            .canonicalize()
            .expect("canonical")
            .join("golem.toml");
        assert!(
            answer.starts_with(&format!(
                "apps in {}:\n  app  ios+android  install_script     profiles: eas\n  web  ios          no install_script\n",
                toml.display()
            )),
            "{answer}"
        );
        assert!(answer.ends_with(SESSION_OPEN_OPTIONS), "{answer}");
    }

    #[test]
    fn session_open_help_reads_golem_toml_on_each_call() {
        let dir = project();
        let before = session_open(dir.path(), dir.path(), None).expect("answer");
        assert!(!before.contains("staging"));
        let more = format!("{PROJECT}\n[[apps]]\nname = \"web\"\nprofile = \"staging\"\n");
        std::fs::write(dir.path().join("golem.toml"), more).expect("write golem.toml");
        let after = session_open(dir.path(), dir.path(), None).expect("answer");
        assert!(
            after.contains("web  ios          no install_script  profiles: staging"),
            "{after}"
        );
    }

    #[test]
    fn session_open_help_for_a_flow_lists_its_apps_with_flow_only_profiles() {
        let dir = project();
        std::fs::write(
            dir.path().join("f.test.toml"),
            "[flow]\nname = \"f\"\n\n[[flow.apps]]\nname = \"app\"\n\n[[flow.apps]]\nname = \"app\"\nprofile = \"preview\"\n",
        )
        .expect("write flow");
        let answer = session_open(dir.path(), dir.path(), Some("f.test.toml")).expect("answer");
        assert_eq!(
            answer,
            "apps in f.test.toml, with golem.toml:\n  app  ios+android  install_script  profiles: preview, eas\n\
             profile picks each app's entry; an app without that profile uses its entry with no profile.\n"
        );
        let err = session_open(dir.path(), dir.path(), Some("install")).expect_err("not a flow");
        assert!(err.contains("takes a flow path"), "{err}");
    }

    #[test]
    fn session_open_help_without_a_golem_toml_still_gives_the_options() {
        let dir = tempfile::tempdir().expect("tempdir");
        let answer = session_open(dir.path(), dir.path(), None).expect("answer");
        assert!(answer.starts_with("no golem.toml in or above"), "{answer}");
        assert!(answer.ends_with(SESSION_OPEN_OPTIONS));
    }

    #[test]
    fn the_index_lists_session_open() {
        assert!(help(None, None)
            .expect("index")
            .contains(&format!("- {SESSION_OPEN}: ")));
        assert!(is_session_open("session-open"));
    }
}
