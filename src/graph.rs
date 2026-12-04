//! Knowledge graph: the agent's state as a typed, attributed,
//! temporal multigraph, persisted as two JSONL files
//! (`nodes.jsonl`, `edges.jsonl`) under the data dir — the same
//! format as sessions (`src/session.rs`). SQLite / a native graph
//! store is explicitly future work (design doc §9).
//!
//! The schema is NOT invented here. It reuses the Agent Graph paper
//! (Talluri, "The Agent Graph", 2026 —
//! `~/workspace/agent-graph-paper/final/paper.md`, Definition 1,
//! Table 1) verbatim: node types Agent, Run, Task, Span, Artifact,
//! Check, Verdict, Failure, Memory, EvalCase; edge families causal,
//! dependency, provenance, similarity. Each type below cites where
//! it comes from. The three invariants in `verify_invariants` are
//! the paper's three invariants, checked as graph queries. One
//! deliberate extension: `NodeType::Discovery` (environment
//! discoveries from `crate::discover`) is an oah addition beyond
//! Table 1, marked as such on the variant.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::memory::tokenize;
use crate::trace::Trace;

// ---------------------------------------------------------------------------
// Node types — paper Definition 1 / Table 1, verbatim.
// ---------------------------------------------------------------------------

/// Node types from the Agent Graph paper, Table 1 ("Node types").
/// Each variant is one row of that table.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum NodeType {
    /// Harness, model, and family identity (attrs: name, model, family).
    Agent,
    /// One execution attempt (attrs: status, tokens, cost, duration).
    Run,
    /// Work to be performed (attrs: description, touch-areas, keywords).
    /// Called "Task/Spec" in the paper; named `Task` here.
    Task,
    /// One step within a run (attrs: kind, inputs, outputs, cost).
    Span,
    /// Produced or modified object (attrs: path, branch, report ref).
    Artifact,
    /// Test or assessment (attrs: outcome, exit status, scope).
    Check,
    /// Decision about a run or case (attrs: value, rationale ref).
    Verdict,
    /// Instance of a failure signature (attrs: signature, stage).
    Failure,
    /// Episodic record of a finished run (attrs: summary, touch-areas,
    /// keywords). The durable form is `crate::memory::MemoryRecord`.
    Memory,
    /// Evaluation case (attrs: expected verdict, difficulty).
    /// Called "DatasetCase" in the paper; named `EvalCase` here.
    EvalCase,
    /// oah EXTENSION (not a paper Table 1 row): something the
    /// harness discovered in its environment — an MCP server, a
    /// skill, an instruction file (attrs: kind="discovery",
    /// discovery_kind, source, name, first_seen, last_seen).
    /// Recorded by `crate::discover` so the graph reflects what
    /// the harness knows about its environment; see
    /// `docs/DISCOVERY.md`.
    Discovery,
    /// oah EXTENSION (not a paper Table 1 row): an established
    /// self-improvement lesson (attrs: kind="lesson", lesson_id,
    /// lesson_kind, disposition). Recorded when a lesson is
    /// established and when its disposition is applied, with a
    /// Provenance edge to the Artifact the disposition produced
    /// (a checks file, the standards file, a pending pointer);
    /// see `docs/SKILLS-AND-WORKFLOW.md`.
    Lesson,
}

// ---------------------------------------------------------------------------
// Edge types — the paper's four families, plus typed variants.
// ---------------------------------------------------------------------------

/// Edge types. The paper defines four edge *families* (Table 1,
/// "Edge families"); the typed variants below are the concrete
/// relations named in the paper and in the design doc §9, each mapped
/// to its family:
///
/// | Variant      | Family      | Paper / design-doc relation                  |
/// |--------------|-------------|--------------------------------------------|
/// | `Causal`     | causal      | run–span, span–span, run–verdict           |
/// | `Used`       | causal      | span used an artifact (read/grep); a run   |
/// |              |             | "used" a tool (design doc §9)              |
/// | `ProducedBy` | causal      | span–artifact production (span produced   |
/// |              |             | the artifact)                              |
/// | `Verifies`   | provenance  | verdict *justified-by* check (invariant 1);|
/// |              |             | edge runs Check → Verdict                  |
/// | `DerivedFrom`| provenance  | memory *derived-from* run (invariant 2);   |
/// |              |             | edge runs Memory → Run                     |
/// | `DependsOn`  | dependency  | task–task prerequisite; run depends on     |
/// |              |             | its task                                   |
/// | `FailedWith` | causal      | run/span failed with a failure instance    |
/// | `Dependency` | dependency  | generic dependency (e.g. case–run)         |
/// | `Provenance` | provenance  | generic provenance (e.g. proposal–memory)  |
/// | `Similarity` | similarity  | memory–memory / memory–task; weight in     |
/// |              |             | `attrs["weight"]` (paper: weight in [0,1])|
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum EdgeType {
    Causal,
    Dependency,
    Provenance,
    Similarity,
    Used,
    ProducedBy,
    Verifies,
    DerivedFrom,
    DependsOn,
    FailedWith,
}

impl EdgeType {
    /// The paper family this edge type belongs to.
    pub fn family(&self) -> &'static str {
        match self {
            EdgeType::Causal | EdgeType::Used | EdgeType::ProducedBy | EdgeType::FailedWith => {
                "causal"
            }
            EdgeType::DependsOn | EdgeType::Dependency => "dependency",
            EdgeType::Verifies | EdgeType::DerivedFrom | EdgeType::Provenance => "provenance",
            EdgeType::Similarity => "similarity",
        }
    }
}

// ---------------------------------------------------------------------------
// Nodes and edges
// ---------------------------------------------------------------------------

/// One graph node: a typed, attributed entity (paper Definition 1:
/// τ_V assigns the type, α assigns attributes, τ assigns time).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Node {
    pub id: String,
    pub node_type: NodeType,
    pub label: String,
    #[serde(default)]
    pub attrs: Value,
    pub created_at: f64,
}

impl Node {
    pub fn new(id: impl Into<String>, node_type: NodeType, label: impl Into<String>) -> Self {
        Node {
            id: id.into(),
            node_type,
            label: label.into(),
            attrs: Value::Object(Default::default()),
            created_at: now_secs(),
        }
    }

    pub fn with_attrs(mut self, attrs: Value) -> Self {
        self.attrs = attrs;
        self
    }
}

/// One directed graph edge. The graph is a *multigraph* (paper
/// Definition 1): several edges may join the same pair of nodes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub edge_type: EdgeType,
    #[serde(default)]
    pub attrs: Value,
}

impl Edge {
    pub fn new(from: impl Into<String>, to: impl Into<String>, edge_type: EdgeType) -> Self {
        Edge {
            from: from.into(),
            to: to.into(),
            edge_type,
            attrs: Value::Object(Default::default()),
        }
    }
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ---------------------------------------------------------------------------
// Graph store
// ---------------------------------------------------------------------------

/// The knowledge graph, backed by two JSONL files
/// (`nodes.jsonl`, `edges.jsonl`) in `dir` — default
/// `<data dir>/oah/graph/`, mirroring `session::sessions_dir()`.
/// The files are the durable store; `save()` rewrites them whole
/// from the in-memory vecs.
pub struct Graph {
    dir: PathBuf,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

/// The default graph dir (`<data dir>/oah/graph`).
pub fn default_dir() -> Result<PathBuf> {
    Ok(crate::paths::data_dir()
        .ok_or_else(|| anyhow::anyhow!("no data directory"))?
        .join("oah")
        .join("graph"))
}

impl Graph {
    /// Open the default graph dir (`<data dir>/oah/graph`),
    /// loading any nodes/edges already on disk.
    pub fn open() -> Result<Self> {
        Self::open_at(&default_dir()?)
    }

    /// Open the graph in an explicit dir (tests use a temp dir).
    /// Missing files = empty graph; malformed lines are skipped.
    pub fn open_at(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut nodes = Vec::new();
        let nodes_path = dir.join("nodes.jsonl");
        if nodes_path.exists() {
            let text = std::fs::read_to_string(&nodes_path)
                .with_context(|| format!("reading {}", nodes_path.display()))?;
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(n) = serde_json::from_str::<Node>(line) {
                    nodes.push(n);
                }
            }
        }
        let mut edges = Vec::new();
        let edges_path = dir.join("edges.jsonl");
        if edges_path.exists() {
            let text = std::fs::read_to_string(&edges_path)
                .with_context(|| format!("reading {}", edges_path.display()))?;
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(e) = serde_json::from_str::<Edge>(line) {
                    edges.push(e);
                }
            }
        }
        Ok(Graph {
            dir: dir.to_path_buf(),
            nodes,
            edges,
        })
    }

    /// Alias for `open_at`, for call sites that read "load".
    pub fn load(dir: &Path) -> Result<Self> {
        Self::open_at(dir)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    pub fn edges(&self) -> &[Edge] {
        &self.edges
    }

    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Persist all nodes and edges (whole-file rewrite).
    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut out = String::new();
        for n in &self.nodes {
            out.push_str(&serde_json::to_string(n)?);
            out.push('\n');
        }
        std::fs::write(self.dir.join("nodes.jsonl"), out)?;
        let mut out = String::new();
        for e in &self.edges {
            out.push_str(&serde_json::to_string(e)?);
            out.push('\n');
        }
        std::fs::write(self.dir.join("edges.jsonl"), out)?;
        Ok(())
    }

    /// Add a node (replaces any node with the same id) and persist.
    pub fn add_node(&mut self, node: Node) -> Result<()> {
        if let Some(existing) = self.nodes.iter_mut().find(|n| n.id == node.id) {
            *existing = node;
        } else {
            self.nodes.push(node);
        }
        self.save()
    }

    /// Add an edge (multigraph: duplicates are allowed) and persist.
    pub fn add_edge(&mut self, edge: Edge) -> Result<()> {
        self.edges.push(edge);
        self.save()
    }

    /// Nodes reached by an *outgoing* edge from `id`, optionally
    /// restricted to one edge type. (Incoming neighbours are found
    /// by scanning `edges()`; see `runs_for_file`.)
    pub fn neighbors(&self, id: &str, edge_type: Option<EdgeType>) -> Vec<&Node> {
        self.edges
            .iter()
            .filter(|e| e.from == id && edge_type.map(|t| e.edge_type == t).unwrap_or(true))
            .filter_map(|e| self.node(&e.to))
            .collect()
    }

    /// Runs that touched `path`: Artifact nodes whose
    /// `attrs["path"]` equals it, traced back through `ProducedBy` /
    /// `Used` edges to their spans, then to the runs those spans
    /// belong to (span `attrs["run_id"]`). Deterministic order:
    /// first-seen run order.
    pub fn runs_for_file(&self, path: &str) -> Vec<Node> {
        let mut runs: Vec<Node> = Vec::new();
        let artifact_ids: HashSet<&str> = self
            .nodes
            .iter()
            .filter(|n| {
                n.node_type == NodeType::Artifact && n.attrs.get("path").and_then(|p| p.as_str()) == Some(path)
            })
            .map(|n| n.id.as_str())
            .collect();
        for edge in &self.edges {
            if !artifact_ids.contains(edge.to.as_str()) {
                continue;
            }
            if edge.edge_type != EdgeType::ProducedBy && edge.edge_type != EdgeType::Used {
                continue;
            }
            let Some(span) = self.node(&edge.from) else {
                continue;
            };
            let Some(run_id) = span.attrs.get("run_id").and_then(|v| v.as_str()) else {
                continue;
            };
            if let Some(run) = self.node(run_id) {
                if !runs.iter().any(|r: &Node| r.id == run.id) {
                    runs.push(run.clone());
                }
            }
        }
        runs
    }

    /// Failure nodes whose signature contains `signature`
    /// (case-insensitive substring), e.g. `failures_like("exit code
    /// 4")` finds `check:acceptance:exit code 4`. The paper's
    /// failure taxonomy is a count of such signature matches.
    pub fn failures_like(&self, signature: &str) -> Vec<Node> {
        let needle = signature.to_lowercase();
        self.nodes
            .iter()
            .filter(|n| {
                n.node_type == NodeType::Failure
                    && n.attrs
                        .get("signature")
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_lowercase().contains(&needle))
                        .unwrap_or(false)
            })
            .cloned()
            .collect()
    }

    /// Memory nodes relevant to a task, by token overlap between the
    /// task text and the memory's label + summary + files — the same
    /// tokenisation as `crate::memory::search`, without the
    /// failure/recency boosts (those live in the memory store).
    /// Sorted by overlap desc, then `created_at` desc.
    pub fn memories_for(&self, task: &str) -> Vec<Node> {
        let query_tokens = tokenize(task);
        if query_tokens.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(usize, &Node)> = self
            .nodes
            .iter()
            .filter(|n| n.node_type == NodeType::Memory)
            .filter_map(|n| {
                let mut hay = n.label.clone();
                if let Some(s) = n.attrs.get("summary").and_then(|v| v.as_str()) {
                    hay.push(' ');
                    hay.push_str(s);
                }
                if let Some(files) = n.attrs.get("files").and_then(|v| v.as_array()) {
                    for f in files {
                        if let Some(s) = f.as_str() {
                            hay.push(' ');
                            hay.push_str(s);
                        }
                    }
                }
                let overlap = query_tokens.intersection(&tokenize(&hay)).count();
                if overlap == 0 {
                    None
                } else {
                    Some((overlap, n))
                }
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(b.1.created_at.partial_cmp(&a.1.created_at).unwrap_or(std::cmp::Ordering::Equal))
                .then(a.1.id.cmp(&b.1.id))
        });
        scored.into_iter().map(|(_, n)| n.clone()).collect()
    }

    /// The paper's three invariants, as graph queries. Returns one
    /// human-readable string per violation; empty means the
    /// invariants hold.
    ///
    /// 1. **Justified verdicts** — every Verdict node has a
    ///    `Verifies` edge from a Check node.
    /// 2. **Derived memories** — every Memory node has a
    ///    `DerivedFrom` edge to a Run node.
    /// 3. **Causal spans** — the spans of a run form a causal chain:
    ///    each Span node after the first has a `Causal` edge from
    ///    the previous span (ordered by `attrs["index"]`).
    pub fn verify_invariants(&self) -> Vec<String> {
        let mut violations = Vec::new();

        // (1) Justified verdicts.
        for verdict in self.nodes.iter().filter(|n| n.node_type == NodeType::Verdict) {
            let justified = self.edges.iter().any(|e| {
                e.edge_type == EdgeType::Verifies
                    && e.to == verdict.id
                    && self.node(&e.from).map(|n| n.node_type == NodeType::Check).unwrap_or(false)
            });
            if !justified {
                violations.push(format!(
                    "verdict '{}' ({}) has no justifying check: no Verifies edge from a Check node",
                    verdict.id, verdict.label
                ));
            }
        }

        // (2) Derived memories.
        for memory in self.nodes.iter().filter(|n| n.node_type == NodeType::Memory) {
            let derived = self.edges.iter().any(|e| {
                e.edge_type == EdgeType::DerivedFrom
                    && e.from == memory.id
                    && self.node(&e.to).map(|n| n.node_type == NodeType::Run).unwrap_or(false)
            });
            if !derived {
                violations.push(format!(
                    "memory '{}' ({}) has no source run: no DerivedFrom edge to a Run node",
                    memory.id, memory.label
                ));
            }
        }

        // (3) Causal spans, per run.
        let mut run_ids: Vec<&str> = self
            .nodes
            .iter()
            .filter(|n| n.node_type == NodeType::Run)
            .map(|n| n.id.as_str())
            .collect();
        run_ids.sort_unstable();
        run_ids.dedup();
        for run_id in run_ids {
            let mut spans: Vec<&Node> = self
                .nodes
                .iter()
                .filter(|n| {
                    n.node_type == NodeType::Span
                        && n.attrs.get("run_id").and_then(|v| v.as_str()) == Some(run_id)
                })
                .collect();
            spans.sort_by_key(|n| {
                n.attrs
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(u64::MAX)
            });
            for pair in spans.windows(2) {
                let (prev, span) = (pair[0], pair[1]);
                let linked = self.edges.iter().any(|e| {
                    e.edge_type == EdgeType::Causal && e.from == prev.id && e.to == span.id
                });
                if !linked {
                    violations.push(format!(
                        "run '{run_id}': span '{}' has no Causal edge from previous span '{}'",
                        span.id, prev.id
                    ));
                }
            }
        }
        violations
    }

    /// Memories that cite superseded claims (the write-history
    /// discipline from `crate::memory`): a graph Memory node whose
    /// record id (`memory:<id>`) appears in `superseded` is a
    /// stale claim still presented as current knowledge. Reported
    /// alongside the paper invariants by `oah graph check`; not
    /// one of the paper's three invariants.
    pub fn superseded_memory_violations(
        &self,
        superseded: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        if superseded.is_empty() {
            return Vec::new();
        }
        self.nodes
            .iter()
            .filter(|n| n.node_type == NodeType::Memory)
            .filter(|n| {
                n.id.strip_prefix("memory:")
                    .map(|id| superseded.contains(id))
                    .unwrap_or(false)
            })
            .map(|n| {
                format!(
                    "memory '{}' ({}) cites a superseded claim: a later memory replaced it — recall serves the correction, and this node is history, not the present",
                    n.id, n.label
                )
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Deterministic extraction from a recorded trace
// ---------------------------------------------------------------------------

/// Flatten a trace's spans depth-first, in recorded order
/// (children follow their parent). Extraction reads recorded facts
/// only — it never invents a node or an edge.
fn flatten_spans<'a>(spans: &'a [crate::trace::Span], out: &mut Vec<&'a crate::trace::Span>) {
    for span in spans {
        out.push(span);
        flatten_spans(&span.children, out);
    }
}

/// The command a bash span ran: the `command` string, or the `argv`
/// array joined with spaces. Returns `None` for non-bash spans.
fn bash_command(span: &crate::trace::Span) -> Option<String> {
    if span.name != "bash" {
        return None;
    }
    if let Some(cmd) = span.inputs.get("command").and_then(|v| v.as_str()) {
        return Some(cmd.to_string());
    }
    if let Some(argv) = span.inputs.get("argv").and_then(|v| v.as_array()) {
        let parts: Vec<&str> = argv.iter().filter_map(|v| v.as_str()).collect();
        if !parts.is_empty() {
            return Some(parts.join(" "));
        }
    }
    None
}

/// Extract a graph from a recorded `Trace` — deterministically, with
/// no LLM and no new facts. What is extracted:
///
/// - Run / Task / Agent nodes from `trace.task_id` / `trace.model` /
///   `trace.agent`; Run `DependsOn` Task; Run `Causal`→ Verdict
///   (paper: causal run–verdict).
/// - One Span node per recorded span (flattened, in order), chained
///   Run `Causal`→ first span, then span `Causal`→ span — so
///   invariant 3 holds for extracted graphs.
/// - Artifact nodes for files touched by `read` / `write` / `edit`
///   spans (`inputs["path"]`); `read` spans `Used` the artifact,
///   `write` / `edit` spans `ProducedBy` it. Bash commands are
///   recorded as the span's `attrs["command"]`, not as nodes.
/// - Failure nodes for tool spans with an `error`: the signature is
///   the error's first line; the failing span `FailedWith` the node.
/// - Check nodes for spans named `verify` / `check` (the honest
///   checks of `src/verify.rs`, when a run records them as spans),
///   plus a Verdict node for `trace.status`; each Check `Verifies`
///   the Verdict. A trace with no verify/check span yields a
///   Verdict with no Check — `verify_invariants` then honestly
///   reports the violation (a decision detached from evidence),
///   rather than the extractor inventing a justification.
pub fn extract_from_trace(trace: &Trace) -> (Vec<Node>, Vec<Edge>) {
    let mut nodes: Vec<Node> = Vec::new();
    let mut edges: Vec<Edge> = Vec::new();
    let run_id = format!("run:{}", trace.trace_id);
    let task_id = format!("task:{}", trace.task_id);

    nodes.push(
        Node::new(&run_id, NodeType::Run, &trace.task_id).with_attrs(serde_json::json!({
            "task_id": trace.task_id,
            "model": trace.model,
            "status": trace.status,
            "agent": trace.agent,
        })),
    );
    nodes.push(
        Node::new(&task_id, NodeType::Task, &trace.task_id).with_attrs(serde_json::json!({
            "description": trace.task_id,
        })),
    );
    nodes.push(
        Node::new(format!("agent:{}", trace.agent), NodeType::Agent, &trace.agent)
            .with_attrs(serde_json::json!({ "model": trace.model })),
    );
    edges.push(Edge::new(&run_id, &task_id, EdgeType::DependsOn));
    edges.push(Edge::new(
        format!("agent:{}", trace.agent),
        &run_id,
        EdgeType::Causal,
    ));

    // Verdict for the run's terminal status (paper: causal run–verdict).
    let verdict_id = format!("verdict:{}", trace.trace_id);
    nodes.push(
        Node::new(&verdict_id, NodeType::Verdict, &trace.status).with_attrs(serde_json::json!({
            "value": trace.status,
            "task_id": trace.task_id,
        })),
    );
    edges.push(Edge::new(&run_id, &verdict_id, EdgeType::Causal));

    let mut flat: Vec<&crate::trace::Span> = Vec::new();
    flatten_spans(&trace.spans, &mut flat);

    let mut seen_artifacts: HashSet<String> = HashSet::new();
    let mut prev_span_id: Option<String> = None;
    for (index, span) in flat.iter().enumerate() {
        let span_id = format!("span:{}:{index}", trace.trace_id);
        let mut attrs = serde_json::json!({
            "kind": span.kind,
            "name": span.name,
            "run_id": run_id,
            "index": index,
            "latency_ms": span.latency_ms,
            "cost_usd": span.cost_usd,
            "error": span.error,
        });
        if let Some(cmd) = bash_command(span) {
            attrs["command"] = Value::String(cmd);
        }
        nodes.push(Node::new(&span_id, NodeType::Span, &span.name).with_attrs(attrs));

        // Causal chain: run → first span, span → span (invariant 3).
        match &prev_span_id {
            Some(prev) => edges.push(Edge::new(prev, &span_id, EdgeType::Causal)),
            None => edges.push(Edge::new(&run_id, &span_id, EdgeType::Causal)),
        }
        prev_span_id = Some(span_id.clone());

        // Files touched (tools.rs: read/write/edit take `path`).
        if matches!(span.name.as_str(), "read" | "write" | "edit")
            && span.kind == "tool"
        {
            if let Some(path) = span.inputs.get("path").and_then(|v| v.as_str()) {
                let artifact_id = format!("artifact:{path}");
                if seen_artifacts.insert(path.to_string()) {
                    nodes.push(
                        Node::new(&artifact_id, NodeType::Artifact, path).with_attrs(
                            serde_json::json!({ "path": path }),
                        ),
                    );
                }
                let edge_type = if span.name == "read" {
                    EdgeType::Used
                } else {
                    EdgeType::ProducedBy
                };
                edges.push(Edge::new(&span_id, &artifact_id, edge_type));
            }
        }

        // Failure signature: first line of the tool error.
        if span.kind == "tool" {
            if let Some(err) = &span.error {
                let signature = err.lines().next().unwrap_or("").trim().to_string();
                if !signature.is_empty() {
                    let failure_id = format!("failure:{}:{index}", trace.trace_id);
                    nodes.push(
                        Node::new(&failure_id, NodeType::Failure, &signature).with_attrs(
                            serde_json::json!({
                                "signature": signature,
                                "tool": span.name,
                                "stage": span.name,
                                "run_id": run_id,
                            }),
                        ),
                    );
                    edges.push(Edge::new(&span_id, &failure_id, EdgeType::FailedWith));
                }
            }
        }

        // Checks / verdicts: verify spans, when the run recorded them.
        if span.kind == "tool" || span.kind == "other" {
            let name = span.name.to_lowercase();
            if name.contains("verify") || name.contains("check") {
                let outcome = if span.error.is_some() { "fail" } else { "pass" };
                let check_id = format!("check:{}:{index}", trace.trace_id);
                nodes.push(
                    Node::new(&check_id, NodeType::Check, &span.name).with_attrs(
                        serde_json::json!({
                            "outcome": outcome,
                            "scope": span.name,
                            "run_id": run_id,
                        }),
                    ),
                );
                edges.push(Edge::new(&check_id, &verdict_id, EdgeType::Verifies));
            }
        }
    }

    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{Span, TraceBuilder};
    use serde_json::json;

    fn tmp_graph() -> (Graph, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("oah-graph-{}", uuid::Uuid::new_v4()));
        (Graph::open_at(&dir).unwrap(), dir)
    }

    fn node(id: &str, t: NodeType, label: &str) -> Node {
        Node::new(id, t, label)
    }

    fn span_node(id: &str, run_id: &str, index: u64) -> Node {
        Node::new(id, NodeType::Span, "tool").with_attrs(json!({
            "run_id": run_id, "index": index,
        }))
    }

    #[test]
    fn superseded_memory_nodes_are_flagged() {
        let (mut g, dir) = tmp_graph();
        g.add_node(node("memory:m1", NodeType::Memory, "old claim")).unwrap();
        g.add_node(node("memory:m2", NodeType::Memory, "current claim")).unwrap();
        let superseded: std::collections::HashSet<String> =
            ["m1".to_string()].into_iter().collect();
        let violations = g.superseded_memory_violations(&superseded);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("memory:m1"), "{violations:?}");
        assert!(violations[0].contains("superseded"), "{violations:?}");
        // No superseded ids → no findings.
        assert!(g
            .superseded_memory_violations(&std::collections::HashSet::new())
            .is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn add_and_query_roundtrip() {
        let (mut g, dir) = tmp_graph();
        g.add_node(node("run:1", NodeType::Run, "task-1")).unwrap();
        g.add_node(node("task:1", NodeType::Task, "task-1")).unwrap();
        g.add_edge(Edge::new("run:1", "task:1", EdgeType::DependsOn)).unwrap();
        assert_eq!(g.neighbors("run:1", None).len(), 1);
        assert_eq!(g.neighbors("run:1", Some(EdgeType::Causal)).len(), 0);
        assert_eq!(g.neighbors("run:1", Some(EdgeType::DependsOn)).len(), 1);
        // Reload from disk: the files are the store.
        let reloaded = Graph::load(&dir).unwrap();
        assert_eq!(reloaded.nodes().len(), 2);
        assert_eq!(reloaded.edges().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn runs_for_file_traces_artifact_to_run() {
        let (mut g, dir) = tmp_graph();
        g.add_node(node("run:1", NodeType::Run, "t")).unwrap();
        g.add_node(span_node("span:0", "run:1", 0)).unwrap();
        g.add_node(
            Node::new("artifact:src/verify.rs", NodeType::Artifact, "src/verify.rs")
                .with_attrs(json!({"path": "src/verify.rs"})),
        )
        .unwrap();
        g.add_node(node("run:2", NodeType::Run, "other")).unwrap();
        g.add_edge(Edge::new("span:0", "artifact:src/verify.rs", EdgeType::ProducedBy))
            .unwrap();
        let runs = g.runs_for_file("src/verify.rs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, "run:1");
        assert!(g.runs_for_file("src/nope.rs").is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn failures_like_matches_signature_substring() {
        let (mut g, dir) = tmp_graph();
        g.add_node(
            Node::new("failure:1", NodeType::Failure, "check:acceptance:exit code 4")
                .with_attrs(json!({"signature": "check:acceptance:exit code 4"})),
        )
        .unwrap();
        g.add_node(
            Node::new("failure:2", NodeType::Failure, "timeout")
                .with_attrs(json!({"signature": "timeout after 120s"})),
        )
        .unwrap();
        let hits = g.failures_like("exit code 4");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "failure:1");
        assert_eq!(g.failures_like("EXIT CODE").len(), 1, "case-insensitive");
        assert!(g.failures_like("no such signature").is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn memories_for_ranks_by_overlap() {
        let (mut g, dir) = tmp_graph();
        g.add_node(
            Node::new("mem:1", NodeType::Memory, "revert test notes").with_attrs(json!({
                "summary": "revert test failed on helper import",
                "files": ["src/verify.rs"],
            })),
        )
        .unwrap();
        g.add_node(
            Node::new("mem:2", NodeType::Memory, "revert test notes").with_attrs(json!({
                "summary": "revert test passed",
            })),
        )
        .unwrap();
        let hits = g.memories_for("revert test helper import verify");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id, "mem:1", "more overlap ranks first");
        assert!(g.memories_for("unrelated kubernetes").is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn hand_trace() -> Trace {
        let mut b = TraceBuilder::new("fix-revert-test", "fake-1");
        let mut read = Span::new("tool", "read");
        read.inputs = json!({"path": "src/verify.rs"});
        b.push(read);
        let mut bash = Span::new("tool", "bash");
        bash.inputs = json!({"command": "cargo test"});
        b.push(bash);
        let mut edit = Span::new("tool", "edit");
        edit.inputs = json!({"path": "src/verify.rs"});
        b.push(edit);
        let mut failing = Span::new("tool", "bash");
        failing.inputs = json!({"command": "cargo test --bad"});
        failing.error = Some("exit code 4\nacceptance failed".into());
        b.push(failing);
        let mut verify = Span::new("tool", "verify");
        verify.inputs = json!({"command": "cargo test"});
        b.push(verify);
        b.finish("completed", json!("done"), false)
    }

    #[test]
    fn extract_from_trace_covers_recorded_facts() {
        let trace = hand_trace();
        let (nodes, edges) = extract_from_trace(&trace);
        let has = |t: NodeType, id: &str| {
            nodes.iter().any(|n| n.node_type == t && n.id == id)
        };
        assert!(has(NodeType::Run, &format!("run:{}", trace.trace_id)));
        assert!(has(NodeType::Task, "task:fix-revert-test"));
        assert!(has(NodeType::Artifact, "artifact:src/verify.rs"));
        // One artifact node for one path, even though read + edit touch it.
        assert_eq!(
            nodes.iter().filter(|n| n.node_type == NodeType::Artifact).count(),
            1
        );
        // Both a Used (read) and a ProducedBy (edit) edge to it.
        assert!(edges.iter().any(|e| e.edge_type == EdgeType::Used
            && e.to == "artifact:src/verify.rs"));
        assert!(edges.iter().any(|e| e.edge_type == EdgeType::ProducedBy
            && e.to == "artifact:src/verify.rs"));
        // Bash command recorded on the span node, not invented as a node.
        let bash_span = nodes
            .iter()
            .find(|n| n.node_type == NodeType::Span
                && n.attrs.get("command").and_then(|v| v.as_str()) == Some("cargo test"))
            .expect("bash span carries its command");
        assert_eq!(bash_span.attrs["name"], json!("bash"));
        // Failure signature is the error's first line.
        let failure = nodes.iter().find(|n| n.node_type == NodeType::Failure).unwrap();
        assert_eq!(failure.attrs["signature"], json!("exit code 4"));
        assert!(edges.iter().any(|e| e.edge_type == EdgeType::FailedWith
            && e.to == failure.id));
        // Verify span -> Check -> Verdict.
        assert!(nodes.iter().any(|n| n.node_type == NodeType::Check));
        assert!(edges
            .iter()
            .any(|e| e.edge_type == EdgeType::Verifies));
        // Span chain: run -> span0 -> span1 -> ... (5 spans).
        let span_nodes: Vec<&Node> =
            nodes.iter().filter(|n| n.node_type == NodeType::Span).collect();
        assert_eq!(span_nodes.len(), 5);
        assert!(edges.iter().any(|e| e.edge_type == EdgeType::Causal
            && e.from == format!("run:{}", trace.trace_id)));
    }

    #[test]
    fn invariants_hold_for_extracted_trace_with_verify_span() {
        let trace = hand_trace();
        let (nodes, edges) = extract_from_trace(&trace);
        let dir = std::env::temp_dir().join(format!("oah-graph-{}", uuid::Uuid::new_v4()));
        let mut g = Graph::open_at(&dir).unwrap();
        for n in nodes {
            g.add_node(n).unwrap();
        }
        for e in edges {
            g.add_edge(e).unwrap();
        }
        assert!(g.verify_invariants().is_empty(), "{:?}", g.verify_invariants());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verdict_without_check_is_a_violation() {
        let (mut g, dir) = tmp_graph();
        g.add_node(node("verdict:1", NodeType::Verdict, "completed")).unwrap();
        let v = g.verify_invariants();
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("verdict 'verdict:1'"), "{}", v[0]);
        assert!(v[0].contains("no justifying check"), "{}", v[0]);
        // Justified by a check: violation clears.
        g.add_node(node("check:1", NodeType::Check, "tests")).unwrap();
        g.add_edge(Edge::new("check:1", "verdict:1", EdgeType::Verifies)).unwrap();
        assert!(g.verify_invariants().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn memory_without_run_is_a_violation() {
        let (mut g, dir) = tmp_graph();
        g.add_node(node("mem:1", NodeType::Memory, "orphan memory")).unwrap();
        let v = g.verify_invariants();
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("memory 'mem:1'"), "{}", v[0]);
        assert!(v[0].contains("no source run"), "{}", v[0]);
        g.add_node(node("run:1", NodeType::Run, "t")).unwrap();
        g.add_edge(Edge::new("mem:1", "run:1", EdgeType::DerivedFrom)).unwrap();
        assert!(g.verify_invariants().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn broken_span_chain_is_a_violation() {
        let (mut g, dir) = tmp_graph();
        g.add_node(node("run:1", NodeType::Run, "t")).unwrap();
        g.add_node(span_node("span:0", "run:1", 0)).unwrap();
        g.add_node(span_node("span:1", "run:1", 1)).unwrap();
        g.add_node(span_node("span:2", "run:1", 2)).unwrap();
        g.add_edge(Edge::new("run:1", "span:0", EdgeType::Causal)).unwrap();
        g.add_edge(Edge::new("span:0", "span:1", EdgeType::Causal)).unwrap();
        // span:2 has no Causal edge from span:1 — the chain is broken.
        let v = g.verify_invariants();
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("span:2"), "{}", v[0]);
        assert!(v[0].contains("span:1"), "{}", v[0]);
        g.add_edge(Edge::new("span:1", "span:2", EdgeType::Causal)).unwrap();
        assert!(g.verify_invariants().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn edge_type_families_match_the_paper() {
        assert_eq!(EdgeType::Causal.family(), "causal");
        assert_eq!(EdgeType::ProducedBy.family(), "causal");
        assert_eq!(EdgeType::Used.family(), "causal");
        assert_eq!(EdgeType::FailedWith.family(), "causal");
        assert_eq!(EdgeType::DependsOn.family(), "dependency");
        assert_eq!(EdgeType::Dependency.family(), "dependency");
        assert_eq!(EdgeType::Verifies.family(), "provenance");
        assert_eq!(EdgeType::DerivedFrom.family(), "provenance");
        assert_eq!(EdgeType::Provenance.family(), "provenance");
        assert_eq!(EdgeType::Similarity.family(), "similarity");
    }
}
