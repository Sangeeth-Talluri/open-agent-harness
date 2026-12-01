//! Integration test for the memory + knowledge-graph slice
//! (design doc §9, Agent Graph paper).
//!
//! Flow: write a JSONL session + build a trace, derive a memory
//! record and a graph from them, then query both back. No real model
//! calls, no network, no API keys — everything is recorded facts in
//! a temp dir.

use open_agent_harness::graph::{extract_from_trace, EdgeType, Graph, Node, NodeType, Edge};
use open_agent_harness::memory::{MemoryRecord, MemoryStore};
use open_agent_harness::session::{load_messages, SessionEvent, SessionWriter};
use open_agent_harness::trace::{Span, TraceBuilder};
use open_agent_harness::types::Message;
use serde_json::json;

fn tmp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("oah-memgraph-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn session_trace_memory_graph_roundtrip() {
    let dir = tmp_dir();

    // 1. A session: one user message + one assistant message, JSONL.
    let session_path = dir.join("session.jsonl");
    let mut writer = SessionWriter::create(&session_path).unwrap();
    writer
        .write_event(&SessionEvent::SessionStart {
            session_id: "sess-1".into(),
            provider: "fake".into(),
            model: "fake-1".into(),
            started_at: 1_700_000_000.0,
        })
        .unwrap();
    writer
        .write_event(&SessionEvent::Message {
            message: Message::user_text("fix the revert test"),
        })
        .unwrap();
    writer
        .write_event(&SessionEvent::Message {
            message: Message::assistant_text("fixed it"),
        })
        .unwrap();
    drop(writer);
    let msgs = load_messages(&session_path).unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].text(), "fix the revert test");

    // 2. A trace for the same run: read + failing bash + verify span.
    let mut builder = TraceBuilder::new("fix-revert-test", "fake-1");
    let mut read = Span::new("tool", "read");
    read.inputs = json!({"path": "src/verify.rs"});
    builder.push(read);
    let mut failing = Span::new("tool", "bash");
    failing.inputs = json!({"command": "cargo test"});
    failing.error = Some("exit code 4\nacceptance failed".into());
    builder.push(failing);
    let mut verify = Span::new("tool", "verify");
    verify.inputs = json!({"command": "cargo test"});
    builder.push(verify);
    let trace = builder.finish("completed", json!("fixed it"), false);

    // 3. A memory record derived from that run, stored as JSONL.
    let mut store = MemoryStore::open_at(&dir.join("memory.jsonl")).unwrap();
    let mut record = MemoryRecord::new("sess-1", trace.trace_id.clone(), "revert test failed with exit code 4; the helper import broke the revert check");
    record.verdict = Some("reject".into());
    record.files = vec!["src/verify.rs".into()];
    record.failure_signature = Some("check:acceptance:exit code 4".into());
    record.created_at = 1_700_000_000.0;
    store.append(record.clone()).unwrap();

    // Recall before planning a similar task finds it, with score > 0.
    let hits = store.recall_for_task("revert test exit code", 5);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].record.id, record.id);
    assert!(hits[0].score > 0.0);
    // A second record about something else does not leak in.
    let mut other = MemoryRecord::new("sess-2", "run-2", "kubernetes deploy notes");
    other.created_at = 1_700_000_000.0;
    store.append(other).unwrap();
    assert_eq!(store.recall_for_task("revert test exit code", 5).len(), 1);
    // The store reloads from its JSONL file.
    assert_eq!(MemoryStore::open_at(store.path()).unwrap().all().len(), 2);

    // 4. A graph extracted from the trace, plus the memory node.
    let (nodes, edges) = extract_from_trace(&trace);
    let mut graph = Graph::open_at(&dir.join("graph")).unwrap();
    for n in nodes {
        graph.add_node(n).unwrap();
    }
    for e in edges {
        graph.add_edge(e).unwrap();
    }
    // The memory node, derived from its run (invariant 2).
    let run_id = format!("run:{}", trace.trace_id);
    let memory_node = Node::new(format!("memory:{}", record.id), NodeType::Memory, "revert test failure")
        .with_attrs(json!({
            "summary": record.summary,
            "files": record.files,
            "failure_signature": record.failure_signature,
        }));
    let memory_id = memory_node.id.clone();
    graph.add_node(memory_node).unwrap();
    graph
        .add_edge(Edge::new(&memory_id, &run_id, EdgeType::DerivedFrom))
        .unwrap();

    // Queries over the graph answer the paper's questions.
    let runs = graph.runs_for_file("src/verify.rs");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, run_id);
    let failures = graph.failures_like("exit code 4");
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].attrs["signature"],
        json!("exit code 4")
    );
    let memories = graph.memories_for("revert test exit code");
    assert_eq!(memories.len(), 1);
    assert_eq!(memories[0].id, memory_id);
    // The whole graph satisfies the paper's three invariants.
    assert!(graph.verify_invariants().is_empty(), "{:?}", graph.verify_invariants());

    // And it reloads from its two JSONL files.
    let reloaded = Graph::load(&dir.join("graph")).unwrap();
    assert_eq!(reloaded.nodes().len(), graph.nodes().len());
    assert_eq!(reloaded.edges().len(), graph.edges().len());
    assert!(reloaded.verify_invariants().is_empty());

    std::fs::remove_dir_all(&dir).ok();
}
