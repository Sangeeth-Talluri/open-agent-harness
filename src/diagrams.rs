//! Diagrams: Mermaid (and DOT) renderings of the structures the
//! harness already keeps — the Agent Graph, wayfinder maps — plus
//! the `diagram` agent tool, which lets a run save a Mermaid
//! diagram of its own as part of its artifact bundle.
//!
//! Mermaid is the primary format because GitHub renders it
//! natively in Markdown (READMEs, issues, PRs): a diagram the
//! harness emits is a picture wherever the project's text already
//! lives, with no rendering machinery of our own. Labels are
//! always sanitized before they reach a diagram: node/span text
//! comes from runs (tool output, task text) and is untrusted — a
//! stray `"]` in a label must not be able to break out of its
//! node and rewrite the diagram.

use anyhow::Result;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::graph::{Edge, EdgeType, Graph, Node, NodeType};
use crate::map as wmap;

/// Node budget for one rendered diagram. Past this, the diagram
/// is truncated (and says so, in a comment line) rather than
/// emitting a picture no renderer will survive.
pub const MAX_DIAGRAM_NODES: usize = 300;

/// Label budget (chars) for one diagram node.
pub const MAX_LABEL_CHARS: usize = 80;

/// The diagram keywords `validate_mermaid` accepts as the first
/// meaningful line of a Mermaid source. The list is Mermaid's own
/// diagram-type vocabulary.
pub const MERMAID_KEYWORDS: &[&str] = &[
    "flowchart",
    "graph",
    "sequenceDiagram",
    "classDiagram",
    "stateDiagram",
    "stateDiagram-v2",
    "erDiagram",
    "gantt",
    "pie",
    "gitGraph",
    "mindmap",
    "timeline",
    "userJourney",
    "journey",
    "quadrantChart",
    "requirementDiagram",
    "sankey-beta",
    "xychart-beta",
    "block-beta",
    "packet-beta",
    "architecture-beta",
    "C4Context",
    "C4Container",
    "C4Component",
    "C4Dynamic",
    "C4Deployment",
];

/// Make arbitrary run text safe inside a Mermaid `["..."]` node
/// label: quotes become apostrophes, bracket/semicolon/hash
/// characters (Mermaid syntax) are replaced with harmless
/// look-alikes or dropped, whitespace collapses, and the result
/// is length-capped with an ellipsis when cut. The text is also
/// safe inside a Markdown table cell afterwards (no newlines).
pub fn sanitize_label(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in text.chars() {
        let c = match ch {
            '"' => '\'',
            '[' | ']' | '{' | '}' | '(' | ')' => ' ',
            ';' => ',',
            '#' => ' ',
            c if c.is_control() => ' ',
            c => c,
        };
        if c == ' ' {
            if last_space || out.is_empty() {
                last_space = true;
                continue;
            }
            last_space = true;
            out.push(' ');
        } else {
            last_space = false;
            out.push(c);
        }
    }
    let trimmed = out.trim().to_string();
    if trimmed.chars().count() > max_chars {
        let cut: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    } else {
        trimmed
    }
}

/// Escape arbitrary text for a DOT quoted string.
fn dot_escape(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' => out.push(' '),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// The snake_case name of a node type (matches the graph store's
/// serialization).
pub fn node_type_name(t: NodeType) -> &'static str {
    match t {
        NodeType::Agent => "agent",
        NodeType::Run => "run",
        NodeType::Task => "task",
        NodeType::Span => "span",
        NodeType::Artifact => "artifact",
        NodeType::Check => "check",
        NodeType::Verdict => "verdict",
        NodeType::Failure => "failure",
        NodeType::Memory => "memory",
        NodeType::EvalCase => "eval_case",
        NodeType::Discovery => "discovery",
        NodeType::Lesson => "lesson",
    }
}

/// The snake_case name of an edge type.
pub fn edge_type_name(t: EdgeType) -> &'static str {
    match t {
        EdgeType::Causal => "causal",
        EdgeType::Dependency => "dependency",
        EdgeType::Provenance => "provenance",
        EdgeType::Similarity => "similarity",
        EdgeType::Used => "used",
        EdgeType::ProducedBy => "produced_by",
        EdgeType::Verifies => "verifies",
        EdgeType::DerivedFrom => "derived_from",
        EdgeType::DependsOn => "depends_on",
        EdgeType::FailedWith => "failed_with",
    }
}

/// Assign each node a Mermaid-safe id (`n0`, `n1`, …) in input
/// order. Graph node ids contain `:`, `/`, and worse — none of
/// which Mermaid accepts as an identifier.
fn mermaid_ids(nodes: &[Node]) -> HashMap<String, String> {
    nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.clone(), format!("n{i}")))
        .collect()
}

/// Render graph nodes/edges as a Mermaid flowchart. Node labels
/// carry the node type and its (sanitized) label; edges are
/// labeled with their type. Truncation past `MAX_DIAGRAM_NODES`
/// is announced in a `%%` comment — a partial diagram must not
/// look complete.
pub fn render_mermaid(nodes: &[Node], edges: &[Edge]) -> String {
    let total = nodes.len();
    let shown = total.min(MAX_DIAGRAM_NODES);
    let ids = mermaid_ids(&nodes[..shown]);
    let mut out = String::from("flowchart TD\n");
    if total > shown {
        out.push_str(&format!(
            "%% truncated: showing {shown} of {total} nodes\n"
        ));
    }
    for n in &nodes[..shown] {
        let label = sanitize_label(
            &format!("{}: {}", node_type_name(n.node_type), n.label),
            MAX_LABEL_CHARS,
        );
        out.push_str(&format!("    {}[\"{}\"]\n", ids[&n.id], label));
    }
    for e in edges {
        if let (Some(a), Some(b)) = (ids.get(&e.from), ids.get(&e.to)) {
            out.push_str(&format!(
                "    {} -->|{}| {}\n",
                a,
                edge_type_name(e.edge_type),
                b
            ));
        }
    }
    out
}

/// Render graph nodes/edges as a Graphviz DOT digraph. DOT ids
/// are quoted verbatim (DOT accepts arbitrary quoted ids), so no
/// renaming is needed; labels go through `dot_escape`.
pub fn render_dot(nodes: &[Node], edges: &[Edge]) -> String {
    let total = nodes.len();
    let shown = total.min(MAX_DIAGRAM_NODES);
    let mut out = String::from("digraph oah_graph {\n    rankdir=TD;\n    node [shape=box];\n");
    if total > shown {
        out.push_str(&format!(
            "    // truncated: showing {shown} of {total} nodes\n"
        ));
    }
    let shown_ids: std::collections::HashSet<&str> =
        nodes[..shown].iter().map(|n| n.id.as_str()).collect();
    for n in &nodes[..shown] {
        let label = dot_escape(&format!("{}: {}", node_type_name(n.node_type), n.label));
        let label: String = label.chars().take(MAX_LABEL_CHARS).collect();
        out.push_str(&format!(
            "    \"{}\" [label=\"{}\"];\n",
            dot_escape(&n.id),
            label
        ));
    }
    for e in edges {
        if shown_ids.contains(e.from.as_str()) && shown_ids.contains(e.to.as_str()) {
            out.push_str(&format!(
                "    \"{}\" -> \"{}\" [label=\"{}\"];\n",
                dot_escape(&e.from),
                dot_escape(&e.to),
                edge_type_name(e.edge_type)
            ));
        }
    }
    out.push_str("}\n");
    out
}

/// The subgraph of `run:<session>` in a persisted graph: the run
/// node itself, every node whose id carries the run's trace id
/// (spans, failures, checks, the verdict), and one hop out from
/// those (task, agent, artifacts, memories, checks' verdicts) —
/// without crossing into another run's nodes.
pub fn run_subgraph(g: &Graph, session: &str) -> (Vec<Node>, Vec<Edge>) {
    let run_id = format!("run:{session}");
    let core: Vec<Node> = g
        .nodes()
        .iter()
        .filter(|n| {
            n.id == run_id
                || n.id.starts_with(&format!("span:{session}:"))
                || n.id.starts_with(&format!("failure:{session}:"))
                || n.id.starts_with(&format!("check:{session}:"))
                || n.id == format!("verdict:{session}")
        })
        .cloned()
        .collect();
    if core.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut keep: std::collections::HashSet<String> = core.iter().map(|n| n.id.clone()).collect();
    // One hop out, but never into a different run / its spans.
    for e in g.edges() {
        for (from, to) in [(&e.from, &e.to), (&e.to, &e.from)] {
            if keep.contains(from.as_str()) && !keep.contains(to.as_str()) {
                if let Some(n) = g.node(to) {
                    let foreign = n.node_type == NodeType::Run
                        || (n.node_type == NodeType::Span
                            && n.attrs.get("run_id").and_then(|v| v.as_str())
                                != Some(run_id.as_str()));
                    if !foreign {
                        keep.insert(to.clone());
                    }
                }
            }
        }
    }
    let nodes: Vec<Node> = g
        .nodes()
        .iter()
        .filter(|n| keep.contains(&n.id))
        .cloned()
        .collect();
    let edges: Vec<Edge> = g
        .edges()
        .iter()
        .filter(|e| keep.contains(&e.from) && keep.contains(&e.to))
        .cloned()
        .collect();
    (nodes, edges)
}

/// Render a wayfinder map as a Mermaid flowchart: the
/// destination at the top, tickets grouped under it by state
/// (decisions so far, frontier, blocked, claimed), then fog and
/// out-of-scope; blocking relations drawn as `depends_on` edges
/// between tickets.
pub fn render_map_mermaid(g: &Graph, map: &str) -> String {
    let dest_id = format!("map:{map}");
    let Some(dest) = g.node(&dest_id) else {
        return format!("%% no map '{map}'\nflowchart TD\n    missing[\"no map '{map}'\"]\n");
    };
    let destination = dest
        .attrs
        .get("destination")
        .and_then(|v| v.as_str())
        .unwrap_or(&dest.label);
    let all = wmap::tickets(g, map);
    let front = wmap::frontier(g, map);
    let front_ids: std::collections::HashSet<&str> = front.iter().map(|t| t.id.as_str()).collect();

    // Mermaid-safe short ids: map ticket ids are
    // `map:<name>:ticket:<n>` — keep the trailing number.
    let short = |id: &str| -> String {
        let tail = id.rsplit(':').next().unwrap_or("0");
        format!("t{tail}")
    };

    let mut out = String::from("flowchart TD\n");
    out.push_str(&format!(
        "    dest[\"destination: {}\"]\n",
        sanitize_label(destination, MAX_LABEL_CHARS)
    ));
    let group = |out: &mut String, name: &str, tickets: Vec<&wmap::MapTicket>, note: &str| {
        for t in tickets {
            let label = sanitize_label(
                &format!("[{} · {}] {}", t.ticket_type, t.mode, t.question),
                MAX_LABEL_CHARS,
            );
            out.push_str(&format!("    {}[\"{}\"]\n", short(&t.id), label));
            out.push_str(&format!("    dest -->|{name}| {}\n", short(&t.id)));
            let _ = note;
        }
    };
    let decisions: Vec<&wmap::MapTicket> = all
        .iter()
        .filter(|t| t.role == "ticket" && t.status == "closed")
        .collect();
    let frontier_t: Vec<&wmap::MapTicket> =
        all.iter().filter(|t| front_ids.contains(t.id.as_str())).collect();
    let blocked: Vec<&wmap::MapTicket> = all
        .iter()
        .filter(|t| {
            t.role == "ticket" && t.status == "open" && !front_ids.contains(t.id.as_str())
        })
        .collect();
    let claimed: Vec<&wmap::MapTicket> =
        all.iter().filter(|t| t.status == "claimed").collect();
    let fog: Vec<&wmap::MapTicket> = all.iter().filter(|t| t.role == "fog").collect();
    let oos: Vec<&wmap::MapTicket> = all.iter().filter(|t| t.role == "out_of_scope").collect();
    group(&mut out, "decided", decisions, "");
    group(&mut out, "frontier", frontier_t, "");
    group(&mut out, "blocked", blocked, "");
    group(&mut out, "claimed", claimed, "");
    group(&mut out, "fog", fog, "");
    group(&mut out, "out of scope", oos, "");
    for t in &all {
        for b in &t.blocked_by {
            out.push_str(&format!(
                "    {} -.->|depends_on| {}\n",
                short(&t.id),
                short(b)
            ));
        }
    }
    out
}

/// The sanity check for agent-supplied Mermaid (the `diagram`
/// tool): non-empty, under the size cap, and the first meaningful
/// line starts with a known Mermaid diagram keyword. This is a
/// plausibility gate, not a parser — it catches empty saves and
/// obvious truncations (a source cut mid-token rarely starts
/// cleanly, and a missing start is the common failure).
pub fn validate_mermaid(source: &str) -> Result<(), String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("diagram source is empty".to_string());
    }
    if source.len() > 64 * 1024 {
        return Err(format!(
            "diagram source is {} bytes; the cap is 65536",
            source.len()
        ));
    }
    // Unbalanced code fences suggest the model pasted a fenced
    // block that was cut off; a bare source has no fences at all.
    let fences = trimmed.matches("```").count();
    if fences % 2 == 1 {
        return Err(
            "diagram source has an unbalanced ``` fence — it looks truncated".to_string(),
        );
    }
    let first = trimmed
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty() && !l.starts_with("%%"))
        .unwrap_or("");
    let first_word = first.split_whitespace().next().unwrap_or("");
    if MERMAID_KEYWORDS.contains(&first_word) {
        return Ok(());
    }
    Err(format!(
        "diagram source must start with a Mermaid diagram keyword ({}), got '{first_word}'",
        MERMAID_KEYWORDS.join(", ")
    ))
}

/// Strip one layer of ``` fences when the model wrapped the
/// source in a Markdown code block despite being told not to.
pub fn unwrap_fences(source: &str) -> String {
    let trimmed = source.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest.strip_prefix("mermaid").unwrap_or(rest);
        if let Some(body) = rest.trim_end().strip_suffix("```") {
            return body.trim().to_string();
        }
    }
    trimmed.to_string()
}

/// Filename-safe slug for a diagram title.
pub fn slugify_title(title: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in title.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let slug = out.trim_matches('-').to_string();
    let slug = if slug.is_empty() { "diagram".to_string() } else { slug };
    slug.chars().take(48).collect::<String>().trim_matches('-').to_string()
}

/// The default directory agent diagrams are saved to: the oah
/// data dir, next to the traces.
pub fn default_diagrams_dir() -> Result<PathBuf> {
    let dir = crate::paths::data_dir()
        .ok_or_else(|| anyhow::anyhow!("no data directory"))?
        .join("oah")
        .join("diagrams");
    Ok(dir)
}

// ---------------------------------------------------------------------------
// The `diagram` tool
// ---------------------------------------------------------------------------

pub const DIAGRAM_TOOL_NAME: &str = "diagram";

/// The `diagram` tool: an agent supplies a title and Mermaid
/// source; the tool sanity-checks the source, saves it as a
/// `.mmd` file in the diagrams dir, and returns the path. The
/// run's artifact bundle later picks the file up (the artifact
/// generator scans the finished trace for `diagram` spans and
/// copies their outputs in), so a diagram drawn mid-run ends up
/// attached to the run that drew it. Registered like every other
/// external tool — same registry, same gate review; its gate
/// subject is the tool name only, so diagram text can never trip
/// (or dodge) the human-only patterns.
pub struct DiagramTool {
    dir: PathBuf,
}

impl DiagramTool {
    pub fn new(dir: PathBuf) -> Self {
        DiagramTool { dir }
    }

    pub fn with_default_paths() -> Result<Self> {
        Ok(DiagramTool::new(default_diagrams_dir()?))
    }

    /// Validate and save one diagram; returns the saved path.
    pub fn save(&self, title: &str, source: &str) -> std::result::Result<PathBuf, String> {
        let source = unwrap_fences(source);
        validate_mermaid(&source)?;
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("diagram: could not create {}: {e}", self.dir.display()))?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = self
            .dir
            .join(format!("{}-{}.mmd", ts, slugify_title(title)));
        let body = format!("# {}\n\n```mermaid\n{}\n```\n", title.trim(), source.trim_end());
        std::fs::write(&path, body)
            .map_err(|e| format!("diagram: could not write {}: {e}", path.display()))?;
        Ok(path)
    }
}

#[async_trait::async_trait]
impl crate::tools::Tool for DiagramTool {
    fn def(&self) -> crate::types::ToolDef {
        crate::types::ToolDef {
            name: DIAGRAM_TOOL_NAME.to_string(),
            description: "Save a Mermaid diagram (architecture, flow, sequence, state) as a .mmd file attached to this run's artifact bundle. Supply a title and bare Mermaid source (no code fences). The source is sanity-checked before saving; the saved path is returned.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "Short human title for the diagram."},
                    "source": {"type": "string", "description": "Bare Mermaid source, e.g. starting with 'flowchart TD'."}
                },
                "required": ["title", "source"]
            }),
        }
    }

    async fn run(
        &self,
        _ctx: &crate::tools::ToolContext,
        input: &serde_json::Value,
    ) -> crate::tools::ToolOutput {
        let title = input.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let source = input.get("source").and_then(|v| v.as_str()).unwrap_or("");
        if title.trim().is_empty() {
            return crate::tools::ToolOutput::err("diagram: missing `title`");
        }
        match self.save(title, source) {
            Ok(path) => crate::tools::ToolOutput {
                content: format!("diagram saved: {}", path.display()),
                is_error: false,
            },
            Err(e) => crate::tools::ToolOutput::err(format!("diagram: {e}")),
        }
    }
}

/// Copy the diagrams a run drew into its artifact bundle. The
/// finished trace is scanned for `diagram` tool spans; each
/// span's output carries the saved path (the tool's result
/// format is `diagram saved: <path>`). Returns the bundle-local
/// file names copied. Best-effort by design: a missing file is
/// skipped, never an artifact failure.
pub fn collect_run_diagrams(trace: &crate::trace::Trace, bundle_dir: &Path) -> Vec<String> {
    fn walk(span: &crate::trace::Span, out: &mut Vec<PathBuf>) {
        if span.kind == "tool" && span.name == DIAGRAM_TOOL_NAME {
            if let Some(text) = span.outputs.as_str() {
                if let Some(p) = text.strip_prefix("diagram saved: ") {
                    out.push(PathBuf::from(p.trim()));
                }
            }
        }
        for child in &span.children {
            walk(child, out);
        }
    }
    let mut paths = Vec::new();
    for span in &trace.spans {
        walk(span, &mut paths);
    }
    let mut copied = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("diagram-{i}.mmd"));
        let dest = bundle_dir.join(&name);
        if std::fs::copy(p, &dest).is_ok() {
            copied.push(name);
        }
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::NodeType;
    use serde_json::json;

    fn node(id: &str, t: NodeType, label: &str) -> Node {
        Node::new(id, t, label)
    }

    #[test]
    fn sanitize_label_neutralizes_mermaid_syntax() {
        let hostile = "x\"]; n2[\"pwned\"];\n click n2 href \"evil\" #tag";
        let out = sanitize_label(hostile, 80);
        assert!(!out.contains('"'), "{out}");
        assert!(!out.contains('['), "{out}");
        assert!(!out.contains(']'), "{out}");
        assert!(!out.contains(';'), "{out}");
        assert!(!out.contains('#'), "{out}");
        assert!(!out.contains('\n'), "{out}");
    }

    #[test]
    fn sanitize_label_caps_length() {
        let out = sanitize_label(&"a".repeat(200), 20);
        assert_eq!(out.chars().count(), 20);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn mermaid_export_shape_and_ids() {
        let nodes = vec![
            node("run:abc", NodeType::Run, "do the thing"),
            node("task:abc", NodeType::Task, "do the thing"),
            node("span:abc:0", NodeType::Span, "bash"),
        ];
        let edges = vec![
            Edge::new("run:abc", "task:abc", EdgeType::DependsOn),
            Edge::new("run:abc", "span:abc:0", EdgeType::Causal),
        ];
        let out = render_mermaid(&nodes, &edges);
        assert!(out.starts_with("flowchart TD\n"), "{out}");
        assert!(out.contains("n0[\"run: do the thing\"]"), "{out}");
        assert!(out.contains("n0 -->|depends_on| n1"), "{out}");
        assert!(out.contains("n0 -->|causal| n2"), "{out}");
        // No raw graph id leaks in as a Mermaid identifier.
        assert!(!out.contains("run:abc"), "{out}");
    }

    #[test]
    fn dot_export_shape() {
        let nodes = vec![node("run:a\"b", NodeType::Run, "x")];
        let out = render_dot(&nodes, &[]);
        assert!(out.starts_with("digraph oah_graph {"), "{out}");
        assert!(out.contains("\\\""), "{out}");
    }

    #[test]
    fn validate_mermaid_accepts_and_rejects() {
        assert!(validate_mermaid("flowchart TD\n  a --> b").is_ok());
        assert!(validate_mermaid("sequenceDiagram\n  A->>B: hi").is_ok());
        assert!(validate_mermaid("  \n%% comment\ngraph LR\n a-->b").is_ok());
        assert!(validate_mermaid("").is_err());
        assert!(validate_mermaid("hello world, no diagram here").is_err());
        assert!(validate_mermaid("```mermaid\nflowchart TD").is_err(), "unbalanced fence");
        let big = format!("flowchart TD\n{}", "x".repeat(70 * 1024));
        assert!(validate_mermaid(&big).is_err(), "oversize");
    }

    #[test]
    fn unwrap_fences_strips_one_layer() {
        assert_eq!(
            unwrap_fences("```mermaid\nflowchart TD\n a-->b\n```"),
            "flowchart TD\n a-->b"
        );
        assert_eq!(unwrap_fences("flowchart TD"), "flowchart TD");
    }

    #[test]
    fn diagram_tool_save_roundtrip() {
        let dir = std::env::temp_dir().join(format!("oah-diagrams-{}", uuid::Uuid::new_v4()));
        let tool = DiagramTool::new(dir.clone());
        let path = tool
            .save("My Flow", "flowchart TD\n  a --> b")
            .expect("valid diagram saves");
        assert!(path.exists());
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("# My Flow"), "{body}");
        assert!(body.contains("flowchart TD"), "{body}");
        assert!(path.to_string_lossy().ends_with("my-flow.mmd"), "{path:?}");
        // Rejects: no keyword.
        assert!(tool.save("Bad", "just some prose").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn diagram_tool_rejects_via_run() {
        let dir = std::env::temp_dir().join(format!("oah-diagrams-{}", uuid::Uuid::new_v4()));
        let tool = DiagramTool::new(dir.clone());
        let ctx = crate::tools::ToolContext::default();
        let out = crate::tools::Tool::run(
            &tool,
            &ctx,
            &json!({"title": "t", "source": "not a diagram"}),
        )
        .await;
        assert!(out.is_error, "{}", out.content);
        let out = crate::tools::Tool::run(
            &tool,
            &ctx,
            &json!({"title": "t", "source": "flowchart TD\n a-->b"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.starts_with("diagram saved: "), "{}", out.content);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn map_mermaid_renders_states() {
        let dir = std::env::temp_dir().join(format!("oah-mapmmd-{}", uuid::Uuid::new_v4()));
        let mut g = Graph::open_at(&dir).unwrap();
        wmap::create_map(&mut g, "ship", "ship the thing").unwrap();
        let t1 = wmap::add_ticket(&mut g, "ship", "task", "HITL", "decide the queue", &[]).unwrap();
        let t2 = wmap::add_ticket(&mut g, "ship", "task", "AFK", "pick retries", &[t1.clone()])
            .unwrap();
        wmap::add_fog(&mut g, "ship", "maybe a dashboard").unwrap();
        wmap::add_out_of_scope(&mut g, "ship", "no mobile app").unwrap();
        wmap::resolve_ticket(&mut g, &dir, &t1, "durable queue").unwrap();
        let out = render_map_mermaid(&g, "ship");
        assert!(out.starts_with("flowchart TD"), "{out}");
        assert!(out.contains("destination: ship the thing"), "{out}");
        assert!(out.contains("decide the queue"), "{out}");
        assert!(out.contains("pick retries"), "{out}");
        assert!(out.contains("maybe a dashboard"), "{out}");
        assert!(out.contains("no mobile app"), "{out}");
        assert!(out.contains("depends_on"), "{out}");
        let _ = t2;
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn run_subgraph_selects_one_run() {
        let dir = std::env::temp_dir().join(format!("oah-subg-{}", uuid::Uuid::new_v4()));
        let mut g = Graph::open_at(&dir).unwrap();
        g.add_node(node("run:aaa", NodeType::Run, "task a")).unwrap();
        g.add_node(node("run:bbb", NodeType::Run, "task b")).unwrap();
        g.add_node(
            Node::new("span:aaa:0", NodeType::Span, "bash")
                .with_attrs(json!({"run_id": "run:aaa"})),
        )
        .unwrap();
        g.add_node(
            Node::new("span:bbb:0", NodeType::Span, "bash")
                .with_attrs(json!({"run_id": "run:bbb"})),
        )
        .unwrap();
        g.add_node(node("task:x", NodeType::Task, "task a")).unwrap();
        g.add_edge(Edge::new("run:aaa", "span:aaa:0", EdgeType::Causal)).unwrap();
        g.add_edge(Edge::new("run:aaa", "task:x", EdgeType::DependsOn)).unwrap();
        g.add_edge(Edge::new("run:bbb", "span:bbb:0", EdgeType::Causal)).unwrap();
        let (nodes, edges) = run_subgraph(&g, "aaa");
        let ids: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(ids.contains(&"run:aaa"), "{ids:?}");
        assert!(ids.contains(&"span:aaa:0"), "{ids:?}");
        assert!(ids.contains(&"task:x"), "{ids:?}");
        assert!(!ids.contains(&"run:bbb"), "{ids:?}");
        assert!(!ids.contains(&"span:bbb:0"), "{ids:?}");
        assert_eq!(edges.len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }
}
