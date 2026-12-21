//! A flow file as the viewer's Flow tab shows it: its blocks in plain
//! terms, the ways the runner can move between them, a flowchart of those
//! as SVG and as Mermaid, and the lines of the file each block takes.
//!
//! The edges follow `golem_runner::executor`'s walk: the `start` block
//! first; a block whose `where` misses the device hands on to the next
//! block in the file; otherwise a branch decides (its arms in order, then
//! its else, then `next`), else `next`, else the next block in the file.

use std::fmt::Write as _;

use anyhow::Result;
use golem_parser::{Block, FlowFile};
use serde::Serialize;

/// What the Flow tab draws for one flow file.
#[derive(Debug, Serialize)]
pub struct Chart {
    pub name: String,
    /// The block the flow starts in.
    pub entry: usize,
    pub blocks: Vec<ChartBlock>,
    pub edges: Vec<Edge>,
    /// The `[[data]]` rows a `for_each` block runs once each.
    pub data_rows: usize,
    pub teardown: Vec<ChartStep>,
    pub svg: String,
    pub mermaid: String,
}

#[derive(Debug, Serialize)]
pub struct ChartBlock {
    pub index: usize,
    /// Its name, or the `block_N` the runner reports an unnamed block as.
    pub name: String,
    /// First and last line (1-based) of the block in the file.
    pub lines: Option<(usize, usize)>,
    pub steps: Vec<ChartStep>,
    pub for_each: Option<String>,
    /// The `where` guard as written: `os = "ios"`.
    #[serde(rename = "where")]
    pub guard: Option<String>,
    pub run_flow: Option<String>,
    pub max_iterations: Option<u64>,
    pub next: Option<String>,
    pub branch: Vec<Arm>,
}

#[derive(Debug, Serialize)]
pub struct ChartStep {
    pub action: String,
    /// The step's target as the Steps tab shows it.
    pub target: String,
}

#[derive(Debug, Serialize)]
pub struct Arm {
    /// `if_visible "Home"`; none for the else arm.
    pub condition: Option<String>,
    pub goto: String,
}

/// One way the runner can move on. `to` is a block index; none is the end
/// of the flow.
#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Edge {
    pub from: Node,
    pub to: Option<usize>,
    #[serde(flatten)]
    pub kind: EdgeKind,
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq)]
#[serde(tag = "node", content = "index", rename_all = "snake_case")]
pub enum Node {
    Block(usize),
    /// The branch decision after a block's steps.
    Branch(usize),
}

#[derive(Debug, Serialize, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EdgeKind {
    /// From a block into its own branch decision.
    Decide,
    /// The arm at `index` (0-based, as `BranchTaken` numbers arms).
    Arm {
        index: usize,
        condition: String,
    },
    Else,
    /// The block's `next`, after its branch if it has one.
    Next,
    /// On to the next block in the file.
    Fall,
    /// Past a block whose `where` misses the device.
    Skip,
}

/// The chart of `source`, a flow file.
pub fn chart(source: &str) -> Result<Chart> {
    let flow = golem_parser::parse_flow(source)?;
    let spans = block_lines(source);
    let blocks: Vec<ChartBlock> = flow
        .block
        .iter()
        .enumerate()
        .map(|(i, b)| chart_block(i, b, spans.get(i).copied().flatten()))
        .collect();
    let entry = flow
        .flow
        .start
        .as_deref()
        .and_then(|s| index_of(&flow, s))
        .unwrap_or(0);
    let edges = edges(&flow);
    let svg = svg(&blocks, &edges, entry);
    let mermaid = mermaid(&blocks, &edges, entry);
    Ok(Chart {
        name: flow.flow.name.clone(),
        entry,
        blocks,
        edges,
        data_rows: flow.data.len(),
        teardown: flow
            .teardown
            .iter()
            .flat_map(|t| t.steps.iter().map(chart_step))
            .collect(),
        svg,
        mermaid,
    })
}

fn chart_block(index: usize, b: &Block, lines: Option<(usize, usize)>) -> ChartBlock {
    ChartBlock {
        index,
        name: block_name(index, b),
        lines,
        steps: b.steps.iter().map(chart_step).collect(),
        for_each: b.for_each.clone(),
        guard: b.r#where.as_ref().map(|w| {
            let mut parts = Vec::new();
            if let Some(t) = &w.device_type {
                parts.push(format!("type = {t:?}"));
            }
            if let Some(os) = &w.os {
                parts.push(format!("os = {os:?}"));
            }
            if let Some(p) = w.physical {
                parts.push(format!("physical = {p}"));
            }
            parts.join(", ")
        }),
        run_flow: b.run_flow.clone(),
        max_iterations: b.max_iterations,
        next: b.next.clone(),
        branch: b
            .branch
            .iter()
            .map(|a| Arm {
                condition: (!a.is_else()).then(|| a.describe()),
                goto: a.goto.clone(),
            })
            .collect(),
    }
}

fn chart_step(s: &golem_parser::Step) -> ChartStep {
    ChartStep {
        action: s.action.clone(),
        target: golem_runner::executor::step_target(s),
    }
}

fn block_name(index: usize, b: &Block) -> String {
    b.name.clone().unwrap_or_else(|| format!("block_{index}"))
}

fn index_of(flow: &FlowFile, name: &str) -> Option<usize> {
    flow.block
        .iter()
        .position(|b| b.name.as_deref() == Some(name))
}

/// Every way the runner can move between `flow`'s blocks. A goto that names
/// no block draws nothing: validation refuses such a flow before it runs.
fn edges(flow: &FlowFile) -> Vec<Edge> {
    let count = flow.block.len();
    let after = |i: usize| (i + 1 < count).then_some(i + 1);
    let mut out = Vec::new();
    for (i, b) in flow.block.iter().enumerate() {
        let next = b.next.as_deref().map(|n| index_of(flow, n));
        if b.r#where.is_some() && (!b.branch.is_empty() || next.is_some()) {
            out.push(Edge {
                from: Node::Block(i),
                to: after(i),
                kind: EdgeKind::Skip,
            });
        }
        if b.branch.is_empty() {
            match next {
                Some(Some(to)) => out.push(Edge {
                    from: Node::Block(i),
                    to: Some(to),
                    kind: EdgeKind::Next,
                }),
                Some(None) => {}
                None => out.push(Edge {
                    from: Node::Block(i),
                    to: after(i),
                    kind: EdgeKind::Fall,
                }),
            }
            continue;
        }
        out.push(Edge {
            from: Node::Block(i),
            to: Some(i),
            kind: EdgeKind::Decide,
        });
        let mut has_else = false;
        for (arm, a) in b.branch.iter().enumerate() {
            let to = index_of(flow, &a.goto);
            if a.is_else() {
                has_else = true;
                if let Some(to) = to {
                    out.push(Edge {
                        from: Node::Branch(i),
                        to: Some(to),
                        kind: EdgeKind::Else,
                    });
                }
                break;
            }
            if let Some(to) = to {
                out.push(Edge {
                    from: Node::Branch(i),
                    to: Some(to),
                    kind: EdgeKind::Arm {
                        index: arm,
                        condition: a.describe(),
                    },
                });
            }
        }
        if !has_else {
            if let Some(Some(to)) = next {
                out.push(Edge {
                    from: Node::Branch(i),
                    to: Some(to),
                    kind: EdgeKind::Next,
                });
            }
        }
    }
    out
}

/// First and last line of each `[[block]]` table, in file order: from its
/// header to the line before the next top-level table, less the blank and
/// comment lines in between, which belong to what follows.
fn block_lines(source: &str) -> Vec<Option<(usize, usize)>> {
    let Ok(doc) = toml_edit::ImDocument::parse(source) else {
        return Vec::new();
    };
    let mut headers: Vec<usize> = Vec::new();
    for (_, item) in doc.as_table().iter() {
        match item {
            toml_edit::Item::Table(t) => headers.extend(t.span().map(|s| s.start)),
            toml_edit::Item::ArrayOfTables(a) => {
                headers.extend(a.iter().filter_map(|t| t.span().map(|s| s.start)));
            }
            _ => {}
        }
    }
    headers.sort_unstable();
    let lines: Vec<&str> = source.lines().collect();
    let line_of = |offset: usize| source[..offset].matches('\n').count();
    let Some(blocks) = doc.get("block").and_then(|b| b.as_array_of_tables()) else {
        return Vec::new();
    };
    blocks
        .iter()
        .map(|t| {
            let start = t.span()?.start;
            let first = line_of(start);
            let mut last = headers
                .iter()
                .find(|h| **h > start)
                .map_or(lines.len(), |h| line_of(*h))
                .saturating_sub(1);
            while last > first
                && lines
                    .get(last)
                    .is_some_and(|l| l.trim().is_empty() || l.trim_start().starts_with('#'))
            {
                last -= 1;
            }
            Some((first + 1, last + 1))
        })
        .collect()
}

const X0: i32 = 16;
const Y0: i32 = 16;
const CARD_W: i32 = 280;
const CARD_H: i32 = 56;
const DIAMOND_W: i32 = 200;
const DIAMOND_H: i32 = 56;
const END_W: i32 = 96;
const END_H: i32 = 32;
const GAP: i32 = 40;
const LANE_GAP: i32 = 20;
const NAME_CHARS: usize = 30;
const LABEL_CHARS: usize = 26;

/// A drawn node: what it is, and its box.
struct Placed {
    id: String,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Placed {
    fn mid_x(&self) -> i32 {
        self.x + self.w / 2
    }
    fn mid_y(&self) -> i32 {
        self.y + self.h / 2
    }
    fn right(&self) -> i32 {
        self.x + self.w
    }
    fn bottom(&self) -> i32 {
        self.y + self.h
    }
}

/// The column of nodes, top to bottom: each block, its branch decision
/// under it if it has one, and the end.
fn column(blocks: &[ChartBlock]) -> Vec<Placed> {
    let mut out = Vec::new();
    let mut y = Y0;
    let centre = X0 + CARD_W / 2;
    for b in blocks {
        out.push(Placed {
            id: format!("b{}", b.index),
            x: X0,
            y,
            w: CARD_W,
            h: CARD_H,
        });
        y += CARD_H + GAP;
        if !b.branch.is_empty() {
            out.push(Placed {
                id: format!("d{}", b.index),
                x: centre - DIAMOND_W / 2,
                y,
                w: DIAMOND_W,
                h: DIAMOND_H,
            });
            y += DIAMOND_H + GAP;
        }
    }
    out.push(Placed {
        id: "end".into(),
        x: centre - END_W / 2,
        y,
        w: END_W,
        h: END_H,
    });
    out
}

fn node_id(n: Node) -> String {
    match n {
        Node::Block(i) => format!("b{i}"),
        Node::Branch(i) => format!("d{i}"),
    }
}

fn target_id(e: &Edge) -> String {
    match (&e.kind, e.to) {
        (EdgeKind::Decide, Some(i)) => format!("d{i}"),
        (_, Some(i)) => format!("b{i}"),
        (_, None) => "end".into(),
    }
}

/// The edge's text on the chart, if any.
fn edge_label(e: &Edge) -> Option<String> {
    match &e.kind {
        EdgeKind::Arm { condition, .. } => Some(condition.clone()),
        EdgeKind::Else => Some("else".into()),
        EdgeKind::Next if matches!(e.from, Node::Branch(_)) => Some("next".into()),
        EdgeKind::Skip => Some("where misses".into()),
        _ => None,
    }
}

fn edge_kind_name(k: &EdgeKind) -> &'static str {
    match k {
        EdgeKind::Decide => "decide",
        EdgeKind::Arm { .. } => "arm",
        EdgeKind::Else => "else",
        EdgeKind::Next => "next",
        EdgeKind::Fall => "fall",
        EdgeKind::Skip => "skip",
    }
}

fn svg(blocks: &[ChartBlock], edges: &[Edge], entry: usize) -> String {
    let nodes = column(blocks);
    let at = |id: &str| nodes.iter().position(|n| n.id == id);
    // Straight down to the node right under it; round the right-hand side,
    // each such edge in its own lane, otherwise.
    let mut routed: Vec<(usize, usize, usize)> = Vec::new(); // edge, from, to
    for (k, e) in edges.iter().enumerate() {
        let (Some(f), Some(t)) = (at(&node_id(e.from)), at(&target_id(e))) else {
            continue;
        };
        routed.push((k, f, t));
    }
    let side: Vec<&(usize, usize, usize)> = routed
        .iter()
        .filter(|(k, f, t)| *t != f + 1 || edges[*k].kind == EdgeKind::Skip)
        .collect();
    let mut order: Vec<usize> = (0..side.len()).collect();
    order.sort_by_key(|&i| side[i].1.abs_diff(side[i].2));
    let mut lanes: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut lane_of = vec![0usize; side.len()];
    for i in order {
        let (_, f, t) = *side[i];
        let span = (f.min(t), f.max(t));
        let free = lanes
            .iter()
            .position(|taken| taken.iter().all(|&(a, b)| span.1 < a || b < span.0));
        let lane = free.unwrap_or_else(|| {
            lanes.push(Vec::new());
            lanes.len() - 1
        });
        lanes[lane].push(span);
        lane_of[i] = lane;
    }
    // Several edges into one node, or out of one, meet it at their own y.
    let spread = |list: &[usize], k: usize| -> i32 {
        let n = list.len() as i32;
        let j = list.iter().position(|&x| x == k).unwrap_or(0) as i32;
        (2 * j - (n - 1)) * 6
    };
    let lanes_x = X0 + CARD_W + 28;
    let width = lanes_x + LANE_GAP * lanes.len() as i32 + 200;
    let height = nodes.last().map_or(0, |n| n.bottom()) + Y0;

    let mut s = String::new();
    let _ = write!(
        s,
        r#"<svg xmlns="http://www.w3.org/2000/svg" class="flowchart" viewBox="0 0 {width} {height}" width="{width}" height="{height}" role="img" aria-label="Flowchart of the flow's blocks">"#
    );
    s.push_str(r#"<defs><marker id="flow-head" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M0 0 L8 4 L0 8 Z" fill="context-stroke"/></marker></defs>"#);

    let mut labels = String::new();
    for (k, f, t) in &routed {
        let e = &edges[*k];
        let (from, to) = (&nodes[*f], &nodes[*t]);
        let class = format!("edge {}", edge_kind_name(&e.kind));
        let data = format!(
            r#"data-edge="{k}" data-from="{}" data-to="{}" data-kind="{}"{}"#,
            node_id(e.from),
            target_id(e),
            edge_kind_name(&e.kind),
            match &e.kind {
                EdgeKind::Arm { index, .. } => format!(r#" data-arm="{index}""#),
                _ => String::new(),
            }
        );
        let label = edge_label(e);
        if let Some(i) = side.iter().position(|(sk, _, _)| sk == k) {
            let out_of: Vec<usize> = side
                .iter()
                .filter(|(_, sf, _)| sf == f)
                .map(|(sk, _, _)| *sk)
                .collect();
            let into: Vec<usize> = side
                .iter()
                .filter(|(_, _, st)| st == t)
                .map(|(sk, _, _)| *sk)
                .collect();
            let lx = lanes_x + LANE_GAP * lane_of[i] as i32;
            let y1 = from.mid_y() + spread(&out_of, *k);
            let y2 = to.mid_y() + spread(&into, *k);
            let _ = write!(
                s,
                r#"<path class="{class}" {data} d="M {} {y1} H {lx} V {y2} H {}" fill="none" marker-end="url(#flow-head)"/>"#,
                from.right(),
                to.right() + 2,
            );
            if let Some(text) = label {
                let _ = write!(
                    labels,
                    r#"<text class="edge-label" {data} x="{}" y="{}">{}<title>{}</title></text>"#,
                    lx + 6,
                    y1 - 4,
                    esc(&clip(&text, LABEL_CHARS)),
                    esc(&text)
                );
            }
        } else {
            let x = from.mid_x();
            let _ = write!(
                s,
                r#"<path class="{class}" {data} d="M {x} {} V {}" fill="none" marker-end="url(#flow-head)"/>"#,
                from.bottom(),
                to.y - 2,
            );
            if let Some(text) = label {
                let _ = write!(
                    labels,
                    r#"<text class="edge-label" {data} x="{}" y="{}">{}<title>{}</title></text>"#,
                    x + 8,
                    (from.bottom() + to.y) / 2 + 4,
                    esc(&clip(&text, LABEL_CHARS)),
                    esc(&text)
                );
            }
        }
    }

    for n in &nodes {
        if let Some(b) = n.id.strip_prefix('b').and_then(|i| i.parse::<usize>().ok()) {
            let b = &blocks[b];
            let start = if b.index == entry { " entry" } else { "" };
            let _ = write!(
                s,
                r#"<g class="node block{start}" data-block="{}"><rect x="{}" y="{}" width="{}" height="{}" rx="10"/><text class="name" x="{}" y="{}">{}<title>{}</title></text><text class="sub" x="{}" y="{}">{}</text></g>"#,
                b.index,
                n.x,
                n.y,
                n.w,
                n.h,
                n.x + 14,
                n.y + 23,
                esc(&clip(&b.name, NAME_CHARS)),
                esc(&b.name),
                n.x + 14,
                n.y + 42,
                esc(&clip(&block_note(b), NAME_CHARS + 8)),
            );
        } else if let Some(b) = n.id.strip_prefix('d') {
            let _ = write!(
                s,
                r#"<g class="node decision" data-branch="{b}"><path d="M {} {} L {} {} L {} {} L {} {} Z"/><text x="{}" y="{}">branch</text></g>"#,
                n.mid_x(),
                n.y,
                n.right(),
                n.mid_y(),
                n.mid_x(),
                n.bottom(),
                n.x,
                n.mid_y(),
                n.mid_x(),
                n.mid_y() + 4,
            );
        } else {
            let _ = write!(
                s,
                r#"<g class="node end"><rect x="{}" y="{}" width="{}" height="{}" rx="{}"/><text x="{}" y="{}">end</text></g>"#,
                n.x,
                n.y,
                n.w,
                n.h,
                n.h / 2,
                n.mid_x(),
                n.mid_y() + 4,
            );
        }
    }
    s.push_str(&labels);
    s.push_str("</svg>");
    s
}

/// The card's second line: steps, and what makes the block run otherwise.
fn block_note(b: &ChartBlock) -> String {
    let mut parts = vec![match b.steps.len() {
        1 => "1 step".to_string(),
        n => format!("{n} steps"),
    }];
    if b.for_each.is_some() {
        parts.push("each data row".into());
    }
    if let Some(w) = &b.guard {
        parts.push(format!("where {w}"));
    }
    if let Some(f) = &b.run_flow {
        parts.push(format!("runs {f}"));
    }
    if let Some(m) = b.max_iterations {
        parts.push(format!("max {m}"));
    }
    parts.join(" · ")
}

fn mermaid(blocks: &[ChartBlock], edges: &[Edge], entry: usize) -> String {
    let mut s = String::from("flowchart TD\n");
    let _ = writeln!(s, "  start((start)) --> b{entry}");
    for b in blocks {
        let _ = writeln!(
            s,
            "  b{}[\"{}<br/>{}\"]",
            b.index,
            mermaid_text(&b.name),
            mermaid_text(&block_note(b))
        );
        if !b.branch.is_empty() {
            let _ = writeln!(s, "  d{}{{branch}}", b.index);
        }
    }
    s.push_str("  end_([end])\n");
    for e in edges {
        let to = match target_id(e).as_str() {
            "end" => "end_".to_string(),
            id => id.to_string(),
        };
        let arrow = if e.kind == EdgeKind::Skip {
            "-.->"
        } else {
            "-->"
        };
        match edge_label(e) {
            Some(l) => {
                let _ = writeln!(
                    s,
                    "  {} {arrow}|\"{}\"| {to}",
                    node_id(e.from),
                    mermaid_text(&l)
                );
            }
            None => {
                let _ = writeln!(s, "  {} {arrow} {to}", node_id(e.from));
            }
        }
    }
    s
}

/// Text inside a quoted Mermaid label: its quotes and markup as entities.
fn mermaid_text(s: &str) -> String {
    s.replace('&', "#amp;")
        .replace('"', "#quot;")
        .replace('<', "#lt;")
        .replace('>', "#gt;")
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(from: Node, to: Option<usize>, kind: EdgeKind) -> Edge {
        Edge { from, to, kind }
    }

    const BRANCHING: &str = r#"
[flow]
name = "Sign in"

[[block]]
name = "launch"
steps = [{ action = "launch", app = "shop" }]

[[block]]
name = "sign_in"
steps = [
  { action = "tap", on_text = "Sign in" },
]
# Either way the tour is handled.
[[block.branch]]
if_visible = "Welcome tour"
goto = "skip_tour"
[[block.branch]]
goto = "browse"

# Only seen once.
[[block]]
name = "skip_tour"
steps = [{ action = "tap", on_text = "Skip" }]
next = "browse"

[[block]]
name = "browse"
for_each = "data"
steps = [{ action = "assert_visible", on_text = "Lamp" }]

[[block]]
name = "apple_pay"
where = { os = "ios" }
steps = [{ action = "tap", on_text = "Pay" }]

[[data]]
term = "lamp"
"#;

    #[test]
    fn blocks_fall_through_branch_by_arm_then_else_and_follow_next() {
        let c = chart(BRANCHING).expect("chart");
        assert_eq!(c.entry, 0);
        assert_eq!(
            c.edges,
            vec![
                edge(Node::Block(0), Some(1), EdgeKind::Fall),
                edge(Node::Block(1), Some(1), EdgeKind::Decide),
                edge(
                    Node::Branch(1),
                    Some(2),
                    EdgeKind::Arm {
                        index: 0,
                        condition: "if_visible \"Welcome tour\"".into()
                    }
                ),
                edge(Node::Branch(1), Some(3), EdgeKind::Else),
                edge(Node::Block(2), Some(3), EdgeKind::Next),
                edge(Node::Block(3), Some(4), EdgeKind::Fall),
                edge(Node::Block(4), None, EdgeKind::Fall),
            ],
            "a where block that falls through needs no skip edge of its own"
        );
        assert_eq!(c.data_rows, 1);
    }

    #[test]
    fn each_block_spans_its_header_to_its_last_line_less_what_leads_the_next() {
        let c = chart(BRANCHING).expect("chart");
        let lines: Vec<_> = c.blocks.iter().map(|b| b.lines).collect();
        assert_eq!(
            lines,
            vec![
                Some((5, 7)),
                Some((9, 19)),
                Some((22, 25)),
                Some((27, 30)),
                Some((32, 35)),
            ],
            "branch tables stay in their block; comments and blank lines before a table go with it"
        );
    }

    #[test]
    fn blocks_read_as_the_steps_tab_names_them_with_their_guards_as_written() {
        let c = chart(BRANCHING).expect("chart");
        let sign_in = &c.blocks[1];
        assert_eq!(sign_in.steps[0].action, "tap");
        assert_eq!(sign_in.steps[0].target, "on_text=\"Sign in\"");
        assert_eq!(
            sign_in.branch[0].condition.as_deref(),
            Some("if_visible \"Welcome tour\"")
        );
        assert_eq!(
            sign_in.branch[1].condition, None,
            "the else arm has no condition"
        );
        assert_eq!(c.blocks[4].guard.as_deref(), Some("os = \"ios\""));
        assert_eq!(c.blocks[3].for_each.as_deref(), Some("data"));
    }

    #[test]
    fn a_where_block_that_jumps_skips_on_to_the_next_block_in_the_file() {
        let c = chart(
            r#"
[flow]
name = "f"
start = "b"
[[block]]
name = "a"
[[block]]
name = "b"
where = { os = "android" }
next = "a"
[[block]]
name = "c"
[[block.branch]]
if_var = "n"
gte = 2
goto = "a"
"#,
        )
        .expect("chart");
        assert_eq!(c.entry, 1, "start names the entry block");
        assert_eq!(
            c.edges,
            vec![
                edge(Node::Block(0), Some(1), EdgeKind::Fall),
                edge(Node::Block(1), Some(2), EdgeKind::Skip),
                edge(Node::Block(1), Some(0), EdgeKind::Next),
                edge(Node::Block(2), Some(2), EdgeKind::Decide),
                edge(
                    Node::Branch(2),
                    Some(0),
                    EdgeKind::Arm {
                        index: 0,
                        condition: "if_var n gte 2".into()
                    }
                ),
            ],
            "a branch with no else and no next has no way on: the run fails there"
        );
    }

    #[test]
    fn the_svg_marks_each_node_and_edge_for_the_page_and_escapes_names() {
        let c = chart(
            r#"
[flow]
name = "f"
[[block]]
name = "a<b>&\"c\""
next = "a<b>&\"c\""
"#,
        )
        .expect("chart");
        assert!(c.svg.contains(r#"data-block="0""#));
        assert!(c
            .svg
            .contains(r#"data-edge="0" data-from="b0" data-to="b0" data-kind="next""#));
        assert!(c.svg.contains("a&lt;b&gt;&amp;&quot;c&quot;"));
        assert!(!c.svg.contains("<b>"), "a name never becomes markup");
        assert!(
            !c.svg.contains("style="),
            "the page's CSP refuses inline styles"
        );
    }

    #[test]
    fn mermaid_names_nodes_by_index_and_quotes_every_label() {
        let c = chart(BRANCHING).expect("chart");
        let expected = "flowchart TD
  start((start)) --> b0
  b0[\"launch<br/>1 step\"]
  b1[\"sign_in<br/>1 step\"]
  d1{branch}
  b2[\"skip_tour<br/>1 step\"]
  b3[\"browse<br/>1 step · each data row\"]
  b4[\"apple_pay<br/>1 step · where os = #quot;ios#quot;\"]
  end_([end])
  b0 --> b1
  b1 --> d1
  d1 -->|\"if_visible #quot;Welcome tour#quot;\"| b2
  d1 -->|\"else\"| b3
  b2 --> b3
  b3 --> b4
  b4 --> end_
";
        assert_eq!(c.mermaid, expected);
    }
}
