# INTEGRATION.md — wiring memory + knowledge graph into `oah`

Status: **library only**. `src/memory.rs` and `src/graph.rs` are
implemented and tested; nothing in this file is wired into the CLI
or the agent loop yet. The patches below are exact — apply them in a
follow-up slice. Do **not** apply them by editing around the
anchors: each patch names the file, the anchor lines (as of HEAD
`b557423` + this slice), and the code to insert.

Design source: `docs/plans/unified-loop-orchestrator.md` §9.
Schema source: the Agent Graph paper
(`~/workspace/agent-graph-paper/final/paper.md`, Definition 1,
Table 1) — node/edge types are reused verbatim, no second schema.

Retrieval is **token-overlap only** (no embeddings, no new
dependencies, no SQLite — SQLite is explicitly future work).
`MemoryStore::search` scores shared-token overlap between the query
and (summary + files + failure signature), ×1.5 for failure
verdicts/signatures, plus a recency bonus in (0, 0.5]; zero-overlap
records are never hits.

Storage (defaults, mirroring `session::sessions_dir()`):

- memories: `<data dir>/oah/memory.jsonl` (`MemoryStore::open()`)
- graph: `<data dir>/oah/graph/nodes.jsonl` +
  `<data dir>/oah/graph/edges.jsonl` (`Graph::open()`)

---

## 1. `oah memory search <query>` — `src/main.rs`

### 1a. Add the subcommand (anchor: `enum Command`, ~line 34)

```rust
#[derive(Subcommand)]
enum Command {
    /// Run one task through the agent loop.
    Run(RunArgs),
    /// Interactive chat (REPL) with session persistence.
    Chat(RunArgs),
    /// Manage credentials.
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Check the local setup: config, credentials, git.
    Doctor,
    /// Run the configured honest checks, optionally with the revert test.
    Verify {
        /// Also run the revert test (checks must fail without the change).
        #[arg(long)]
        revert_test: bool,
        /// Working directory to verify.
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Search recalled memories from finished runs (token-overlap, no embeddings).
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// List providers, models, families, and auth status.
    Models {
        #[arg(long)]
        provider: Option<String>,
    },
}

/// Subcommands for `oah memory`.
#[derive(Subcommand)]
enum MemoryAction {
    /// Search memories: `oah memory search <query> [--limit N]`.
    Search {
        /// Query text (task description, file path, or failure signature).
        query: String,
        /// Max memories to show (default 5).
        #[arg(long, default_value_t = 5)]
        limit: usize,
    },
}
```

### 1b. Dispatch (anchor: `main()`, ~line 781, the `match cli.command`)

Add one arm, next to the `Verify` arm:

```rust
Command::Memory { action } => cmd_memory(action).map(|_| 0),
```

### 1c. The handler (new function, next to `cmd_verify`, ~line 738)

```rust
use open_agent_harness::memory::MemoryStore;

fn cmd_memory(action: MemoryAction) -> Result<i32> {
    match action {
        MemoryAction::Search { query, limit } => {
            let store = MemoryStore::open()?;
            let hits = store.search(&query, limit);
            if hits.is_empty() {
                println!("no memories match '{query}'");
                return Ok(0);
            }
            for h in hits {
                println!(
                    "[{:.2}] {} (run {}, verdict {:?})",
                    h.score, h.record.summary, h.record.source_run, h.record.verdict
                );
                if !h.record.files.is_empty() {
                    println!("  files: {}", h.record.files.join(", "));
                }
                if let Some(sig) = &h.record.failure_signature {
                    println!("  failure: {sig}");
                }
            }
            Ok(0)
        }
    }
}
```

### 1d. Tests for the handler

Add a `#[cfg(test)]` case in `main.rs` or an integration test that
opens a `MemoryStore` in a temp dir, appends two records (one
failure, one success, same overlap), and asserts the failure ranks
first — the same assertions as `memory::tests::
failure_boost_beats_equal_overlap_success`.

---

## 2. `oah graph <entity>` — `src/main.rs`

### 2a. Add the subcommand (anchor: `enum Command`, ~line 34)

```rust
    /// Query the knowledge graph: `oah graph <entity>`.
    Graph {
        #[command(subcommand)]
        action: GraphAction,
    },
```

```rust
/// Subcommands for `oah graph`.
#[derive(Subcommand)]
enum GraphAction {
    /// Show everything the graph knows about a file path.
    File {
        /// File path, e.g. `src/verify.rs`.
        path: String,
    },
    /// Show failures with a matching signature, e.g. `exit code 4`.
    Failures {
        /// Failure-signature substring (case-insensitive).
        signature: String,
    },
    /// Show memories relevant to a task description.
    Memories {
        /// Task description.
        task: String,
    },
    /// Check the paper's three invariants and print violations.
    Check,
}
```

### 2b. Dispatch (anchor: `main()`, ~line 781)

```rust
Command::Graph { action } => cmd_graph(action).map(|_| 0),
```

### 2c. The handler (new function, next to `cmd_verify`)

```rust
use open_agent_harness::graph::Graph;

fn cmd_graph(action: GraphAction) -> Result<i32> {
    let graph = Graph::open()?;
    match action {
        GraphAction::File { path } => {
            for run in graph.runs_for_file(&path) {
                println!("run {} — {} ({})", run.id, run.label,
                    run.attrs.get("status").and_then(|v| v.as_str()).unwrap_or("?"));
            }
            Ok(0)
        }
        GraphAction::Failures { signature } => {
            for f in graph.failures_like(&signature) {
                println!("{} — {}", f.id,
                    f.attrs.get("signature").and_then(|v| v.as_str()).unwrap_or(""));
            }
            Ok(0)
        }
        GraphAction::Memories { task } => {
            for m in graph.memories_for(&task) {
                println!("{} — {}", m.id, m.label);
            }
            Ok(0)
        }
        GraphAction::Check => {
            let violations = graph.verify_invariants();
            if violations.is_empty() {
                println!("graph invariants: OK");
                Ok(0)
            } else {
                for v in &violations {
                    println!("VIOLATION: {v}");
                }
                Ok(1)
            }
        }
    }
}
```

---

## 3. Recall before planning — `src/agent.rs`

Anchor: `Agent::run`, right after the spec gate (~line 256–268)
and before `let mut messages = initial_messages;` (~line 269).
Insert the recall there so the brief is in context before the first
model call, and record which memories were injected (paper §4:
auditability — the run records exactly which memory ids informed
it).

```rust
use open_agent_harness::memory::{recall_for_task, MemoryStore};

// ... inside Agent::run, after the spec-gate block, before
// `let mut messages = initial_messages;`:

// Memory recall (design doc §9, paper §4): before planning, query
// the graph-backed memory store for this task and put the shortlist
// in context. Failures rank first — they teach more. A missing or
// unreadable store must never fail a run: recall is advisory.
let task_text = initial_messages
    .iter()
    .find(|m| m.role == crate::types::Role::User)
    .map(|m| m.text())
    .unwrap_or_default();
let mut memory_brief = String::new();
if !task_text.trim().is_empty() {
    if let Ok(store) = MemoryStore::open() {
        let recalled = recall_for_task(&store, &task_text, 5);
        if !recalled.is_empty() {
            let ids: Vec<&str> = recalled.iter().map(|h| h.record.id.as_str()).collect();
            builder.trace.meta["memory_ids"] = serde_json::json!(ids);
            memory_brief = recalled
                .iter()
                .map(|h| {
                    format!(
                        "- [score {:.2}] {} (run {}, verdict {:?})",
                        h.score, h.record.summary, h.record.source_run, h.record.verdict
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
    }
}
let mut messages = initial_messages;
if !memory_brief.is_empty() {
    messages.insert(
        1.min(messages.len()),
        Message::user_text(format!(
            "[memory brief — relevant lessons from earlier runs; \
             a rejected run is shown because its failure is instructive]\n{memory_brief}"
        )),
    );
}
```

Notes:

- The brief is inserted as a user message after the task message
  (index 1), never as a system prompt change, so the spec text in
  `system_prompt()` is untouched.
- `builder.trace.meta["memory_ids"]` records the injected memory
  ids in the trace, so a later evaluator can reconstruct what the
  run was shown (paper §4).
- `MemoryStore::open()` failing (e.g. no data dir) is swallowed
  deliberately: recall must not break a run that has no memories
  yet. The first run on a fresh machine has an empty store.
- The `task_text` is the first user message, i.e. the task passed
  to `Agent::run` — in `cmd_run` that is `args.task`.

---

## 4. Extract after verify — `src/main.rs` (`cmd_run` + `cmd_verify`)

### 4a. After a run: `cmd_run`, ~line 460

Anchor: right after `let tp = trace_path(&args)?;` /
`std::fs::write(&tp, outcome.trace.to_json())?;` — the trace is
already on disk and `outcome.trace` is in hand. Insert:

```rust
use open_agent_harness::graph::{extract_from_trace, Graph};

// ... after writing the trace file in cmd_run:
let (nodes, edges) = extract_from_trace(&outcome.trace);
let mut graph = Graph::open()?;
for node in nodes {
    graph.add_node(node)?;
}
for edge in edges {
    graph.add_edge(edge)?;
}
let violations = graph.verify_invariants();
if !violations.is_empty() {
    eprintln!("[oah] graph invariants:");
    for v in &violations {
        eprintln!("  VIOLATION: {v}");
    }
}
```

### 4b. After verify: `cmd_verify`, ~line 738

`oah verify` runs the checks but does not produce a trace, so
there is nothing for `extract_from_trace` to read yet. The wiring
step is: record the verify run as a check span, then extract.

1. In `cmd_verify`, after `let report =
   open_agent_harness::verify::verify(&cfg.checks, &cwd)?;`,
   build a minimal trace with one `verify` span per check result
   (span name `verify`, `error: Some(reason)` when the check
   failed), then run the same extraction as 4a. The extractor
   turns each `verify` span into a Check node and a
   `Check —Verifies→ Verdict` edge — that is what satisfies
   invariant 1 (every Verdict justified by a Check).
2. The same applies to the revert-test branch: record the baseline
   and reverted runs as two `verify` spans (or two traces) so the
   revert kill is visible in the graph.

Until 4b lands, a graph extracted from a plain `oah run` trace
**will** report an invariant-1 violation (Verdict with no Check),
because the run's verdict is not yet backed by a recorded check.
That is honest behaviour, not a bug: `verify_invariants` reports
it, `oah graph check` exits 1, and the violation disappears once
4b records the checks. Do not "fix" it by inventing a Check node
in the extractor.

### 4c. Writing the memory back (same place as 4a)

After a run completes, also append a `MemoryRecord` so the next
run can recall it (paper invariant 2: every Memory derived from a
Run). Open question for the wiring slice — **decide before
implementing**: what is the record's `summary`? Options: (a) the
extractive compaction summary from `compact_messages` when a
compaction happened, else the final text truncated to ~500 chars;
(b) the final text verbatim. Either way, also add the graph side in
the same step:

```rust
use open_agent_harness::memory::{MemoryRecord, MemoryStore};
use open_agent_harness::graph::{Node, NodeType, Edge, EdgeType};

// ... after 4a, in cmd_run:
let mut record = MemoryRecord::new(
    session_path.to_string_lossy(),
    outcome.trace.trace_id.clone(),
    /* summary — see open question above */,
);
record.verdict = Some(outcome.trace.status.clone());
record.files = /* files touched, from outcome.trace spans */;
let mut store = MemoryStore::open()?;
store.append(record.clone())?;
let memory_id = format!("memory:{}", record.id);
graph.add_node(
    Node::new(&memory_id, NodeType::Memory, &record.summary)
        .with_attrs(serde_json::json!({
            "summary": record.summary,
            "files": record.files,
            "failure_signature": record.failure_signature,
        })),
)?;
graph.add_edge(Edge::new(&memory_id, format!("run:{}", outcome.trace.trace_id), EdgeType::DerivedFrom))?;
```

The `DerivedFrom` edge is what keeps invariant 2 green; a Memory
node added without it is a violation by design.

---

## 5. What this slice deliberately did NOT do

- No CLI commands (`oah memory`, `oah graph`) — patches above.
- No wiring in `agent.rs` (`recall_for_task` before planning) or
  in `main.rs` (`extract_from_trace` after run/verify) — patches
  above.
- No SQLite, no embeddings, no new dependencies — retrieval is
  token-overlap; the graph is two JSONL files.
- No `oah run --eval` and no MCP — separate phases of the design
  doc.
- No change to sessions, trace export, or the agent loop:
  `agent.rs`, `main.rs`, `session.rs`, `trace.rs`, `Cargo.toml`
  untouched by this slice (only `lib.rs` gained two `pub mod`
  lines).

## 6. Known limits of this slice

- `extract_from_trace` creates a Verdict node from
  `trace.status` but a Check node only when the trace contains a
  span named `verify`/`check`. Plain runs therefore violate
  invariant 1 until §4b records verify results — see §4b.
- `extract_from_trace` flattens nested spans depth-first; a
  subagent's spans appear in the parent's chain in recorded
  order, not as a separate run subgraph. Splitting subagent
  traces into their own Run nodes is future work.
- `failures_like` is a case-insensitive substring match on the
  recorded first-line signature — the paper's learned-similarity
  edges are future work, not implemented.
- `Graph::save()` rewrites both files whole on every
  `add_node`/`add_edge`. Fine for a project's history; revisit
  (append-only + SQLite) if the graph gets slow — design doc §9
  decision 4.
