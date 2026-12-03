//! Wayfinder maps (Pocock's wayfinder, via the skill review):
//! a map is a named subgraph in the Agent Graph — a destination
//! node, typed decision tickets hanging off it, fog nodes for
//! work too fuzzy to schedule, and out-of-scope nodes that are
//! recorded precisely so they never reach the frontier.
//!
//! A map has NO build verb. It is a planning surface: tickets
//! are claimed one per session (the claim lock lives beside the
//! graph, in `map-claims.json`), worked, and resolved with a
//! decision. The "decisions so far" section is GENERATED from
//! the closed tickets — never hand-written — so the map cannot
//! drift from what was actually decided. When a map's frontier
//! empties, the settled tickets hand off to a BuildContract
//! (written by `/grill` or by hand) and the build systems take
//! over.
//!
//! Storage: everything is a `NodeType::Task` node (the paper's
//! Task/Spec row) discriminated by `attrs["kind"]`:
//!
//! - destination: `kind = "map"`, `map_role = "destination"`
//! - ticket: `kind = "map_ticket"`, `map_role = "ticket"`,
//!   `ticket_type` ∈ research|prototype|grilling|task,
//!   `mode` ∈ HITL|AFK, `status` ∈ open|claimed|closed,
//!   `question`, and `answer` once resolved
//! - fog: `map_role = "fog"` — visible, unschedulable
//! - out of scope: `map_role = "out_of_scope"` — never on the
//!   frontier, by construction
//!
//! Blocking edges are `EdgeType::DependsOn` from a ticket to
//! each ticket it waits on (the same edge the swarm frontier
//! uses conceptually).

use crate::graph::{Edge, EdgeType, Graph, Node, NodeType};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const TICKET_TYPES: [&str; 4] = ["research", "prototype", "grilling", "task"];

/// One map ticket (or fog / out-of-scope entry), read back from
/// its graph node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapTicket {
    pub id: String,
    pub map: String,
    pub role: String, // ticket | fog | out_of_scope
    pub ticket_type: String,
    pub mode: String, // HITL | AFK
    pub status: String, // open | claimed | closed | fog | out_of_scope
    pub question: String,
    pub answer: Option<String>,
    pub blocked_by: Vec<String>,
}

fn destination_id(map: &str) -> String {
    format!("map:{map}")
}

fn node_map(node: &Node) -> Option<String> {
    node.attrs.get("map").and_then(|v| v.as_str()).map(|s| s.to_string())
}

fn ticket_from_node(g: &Graph, node: &Node) -> Option<MapTicket> {
    let a = &node.attrs;
    let kind = a.get("kind")?.as_str()?;
    if kind != "map_ticket" {
        return None;
    }
    let blocked_by = g
        .edges()
        .iter()
        .filter(|e| e.from == node.id && e.edge_type == EdgeType::DependsOn)
        .map(|e| e.to.clone())
        .collect();
    Some(MapTicket {
        id: node.id.clone(),
        map: node_map(node)?,
        role: a.get("map_role")?.as_str()?.to_string(),
        ticket_type: a
            .get("ticket_type")
            .and_then(|v| v.as_str())
            .unwrap_or("task")
            .to_string(),
        mode: a
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("HITL")
            .to_string(),
        status: a
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("open")
            .to_string(),
        question: a
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        answer: a
            .get("answer")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        blocked_by,
    })
}

/// All tickets/fog/out-of-scope entries of one map, in node
/// (creation) order.
pub fn tickets(g: &Graph, map: &str) -> Vec<MapTicket> {
    g.nodes()
        .iter()
        .filter(|n| node_map(n).as_deref() == Some(map))
        .filter_map(|n| ticket_from_node(g, n))
        .collect()
}

pub fn map_exists(g: &Graph, map: &str) -> bool {
    g.node(&destination_id(map)).is_some()
}

/// Create a map: one destination node. Errors when the map
/// already exists — two destinations with one name would split
/// the subgraph.
pub fn create_map(g: &mut Graph, map: &str, destination: &str) -> Result<()> {
    if map_exists(g, map) {
        return Err(anyhow!("map '{map}' already exists"));
    }
    let node = Node::new(destination_id(map), NodeType::Task, destination).with_attrs(json!({
        "kind": "map",
        "map": map,
        "map_role": "destination",
        "destination": destination,
    }));
    g.add_node(node)?;
    Ok(())
}

fn next_ticket_number(g: &Graph, map: &str) -> usize {
    let prefix = format!("map:{map}:ticket:");
    g.nodes()
        .iter()
        .filter(|n| n.id.starts_with(&prefix))
        .filter_map(|n| n.id[prefix.len()..].parse::<usize>().ok())
        .max()
        .unwrap_or(0)
        + 1
}

fn add_entry(
    g: &mut Graph,
    map: &str,
    role: &str,
    ticket_type: &str,
    mode: &str,
    question: &str,
    blocked_by: &[String],
) -> Result<String> {
    if !map_exists(g, map) {
        return Err(anyhow!("no map '{map}' — create it first (oah map create)"));
    }
    if role == "ticket" && !TICKET_TYPES.contains(&ticket_type) {
        return Err(anyhow!(
            "ticket type '{ticket_type}' is not one of {}",
            TICKET_TYPES.join(", ")
        ));
    }
    if mode != "HITL" && mode != "AFK" {
        return Err(anyhow!("ticket mode must be HITL or AFK, got '{mode}'"));
    }
    for b in blocked_by {
        match g.node(b) {
            Some(n) if node_map(n).as_deref() == Some(map) => {}
            _ => {
                return Err(anyhow!(
                    "blocker '{b}' is not a ticket on map '{map}' — add blockers before the tickets they block"
                ))
            }
        }
    }
    let id = format!("map:{map}:ticket:{}", next_ticket_number(g, map));
    let status = match role {
        "fog" => "fog",
        "out_of_scope" => "out_of_scope",
        _ => "open",
    };
    let node = Node::new(&id, NodeType::Task, question).with_attrs(json!({
        "kind": "map_ticket",
        "map": map,
        "map_role": role,
        "ticket_type": ticket_type,
        "mode": mode,
        "status": status,
        "question": question,
    }));
    g.add_node(node)?;
    // Membership edge to the destination.
    g.add_edge(Edge::new(&id, destination_id(map), EdgeType::Dependency))?;
    for b in blocked_by {
        g.add_edge(Edge::new(&id, b, EdgeType::DependsOn))?;
    }
    Ok(id)
}

/// Add a decision ticket to a map.
pub fn add_ticket(
    g: &mut Graph,
    map: &str,
    ticket_type: &str,
    mode: &str,
    question: &str,
    blocked_by: &[String],
) -> Result<String> {
    add_entry(g, map, "ticket", ticket_type, mode, question, blocked_by)
}

/// Add a fog node: real, named, and deliberately unschedulable
/// until it is sharpened into tickets.
pub fn add_fog(g: &mut Graph, map: &str, text: &str) -> Result<String> {
    add_entry(g, map, "fog", "task", "HITL", text, &[])
}

/// Add an out-of-scope node: recorded so the boundary is
/// explicit; never on the frontier, by construction.
pub fn add_out_of_scope(g: &mut Graph, map: &str, text: &str) -> Result<String> {
    add_entry(g, map, "out_of_scope", "task", "HITL", text, &[])
}

/// The map's frontier: open tickets whose blockers are all
/// closed. Fog and out-of-scope entries are never on it.
pub fn frontier(g: &Graph, map: &str) -> Vec<MapTicket> {
    let all = tickets(g, map);
    let closed: std::collections::HashSet<&str> = all
        .iter()
        .filter(|t| t.status == "closed")
        .map(|t| t.id.as_str())
        .collect();
    all.iter()
        .filter(|t| t.role == "ticket" && t.status == "open")
        .filter(|t| t.blocked_by.iter().all(|b| closed.contains(b.as_str())))
        .cloned()
        .collect()
}

/// Decisions so far, GENERATED from the closed tickets — the
/// map never carries a hand-written decisions list that could
/// drift from the record.
pub fn decisions_so_far(g: &Graph, map: &str) -> Vec<(String, String)> {
    tickets(g, map)
        .into_iter()
        .filter(|t| t.role == "ticket" && t.status == "closed")
        .map(|t| (t.question, t.answer.unwrap_or_default()))
        .collect()
}

/// Render the whole map: destination, generated decisions,
/// frontier, blocked tickets, fog, and the out-of-scope list.
pub fn render_map(g: &Graph, map: &str) -> String {
    let Some(dest) = g.node(&destination_id(map)) else {
        return format!("no map '{map}'");
    };
    let destination = dest
        .attrs
        .get("destination")
        .and_then(|v| v.as_str())
        .unwrap_or(&dest.label);
    let all = tickets(g, map);
    let mut out = format!("map '{map}'\ndestination: {destination}\n");
    let decisions = decisions_so_far(g, map);
    out.push_str(&format!("\ndecisions so far ({}) — generated from closed tickets:\n", decisions.len()));
    if decisions.is_empty() {
        out.push_str("  (none yet)\n");
    }
    for (q, a) in &decisions {
        out.push_str(&format!("  - {q}\n    → {a}\n"));
    }
    let front = frontier(g, map);
    out.push_str(&format!("\nfrontier ({} claimable):\n", front.len()));
    if front.is_empty() {
        out.push_str("  (empty)\n");
    }
    for t in &front {
        out.push_str(&format!("  - {} [{} · {}] {}\n", t.id, t.ticket_type, t.mode, t.question));
    }
    let blocked: Vec<&MapTicket> = all
        .iter()
        .filter(|t| t.role == "ticket" && t.status == "open" && !front.iter().any(|f| f.id == t.id))
        .collect();
    if !blocked.is_empty() {
        out.push_str("\nblocked:\n");
        for t in blocked {
            out.push_str(&format!(
                "  - {} {} — waiting on {}\n",
                t.id,
                t.question,
                t.blocked_by.join(", ")
            ));
        }
    }
    let claimed: Vec<&MapTicket> = all.iter().filter(|t| t.status == "claimed").collect();
    if !claimed.is_empty() {
        out.push_str("\nclaimed (in a session now):\n");
        for t in claimed {
            out.push_str(&format!("  - {} {}\n", t.id, t.question));
        }
    }
    let fog: Vec<&MapTicket> = all.iter().filter(|t| t.role == "fog").collect();
    if !fog.is_empty() {
        out.push_str("\nfog (too fuzzy to schedule — sharpen into tickets):\n");
        for t in fog {
            out.push_str(&format!("  - {} {}\n", t.id, t.question));
        }
    }
    let oos: Vec<&MapTicket> = all.iter().filter(|t| t.role == "out_of_scope").collect();
    if !oos.is_empty() {
        out.push_str("\nout of scope (never on the frontier):\n");
        for t in oos {
            out.push_str(&format!("  - {} {}\n", t.id, t.question));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Claims: one ticket per session. The lock file lives beside the
// graph (`map-claims.json` in the graph dir): ticket id → session.
// ---------------------------------------------------------------------------

pub fn claims_path(graph_dir: &Path) -> PathBuf {
    graph_dir.join("map-claims.json")
}

pub fn load_claims(graph_dir: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(claims_path(graph_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_claims(graph_dir: &Path, claims: &HashMap<String, String>) -> Result<()> {
    std::fs::create_dir_all(graph_dir)?;
    std::fs::write(claims_path(graph_dir), serde_json::to_string_pretty(claims)?)?;
    Ok(())
}

/// Claim a frontier ticket for `session`. Refuses when the
/// ticket is not on the frontier (blocked, fog, out of scope,
/// already closed) or is claimed by another session — one
/// ticket per session, and a session works one claim at a time
/// per map is NOT enforced across maps, only per ticket.
pub fn claim_ticket(g: &mut Graph, graph_dir: &Path, ticket_id: &str, session: &str) -> Result<()> {
    let ticket = tickets_all(g)
        .into_iter()
        .find(|t| t.id == ticket_id)
        .ok_or_else(|| anyhow!("no map ticket '{ticket_id}'"))?;
    if ticket.role != "ticket" {
        return Err(anyhow!(
            "'{ticket_id}' is a {} entry — only decision tickets can be claimed",
            ticket.role
        ));
    }
    let mut claims = load_claims(graph_dir);
    if let Some(holder) = claims.get(ticket_id) {
        if holder != session {
            return Err(anyhow!(
                "ticket '{ticket_id}' is already claimed by session '{holder}'"
            ));
        }
        return Ok(());
    }
    let on_frontier = frontier(g, &ticket.map).iter().any(|t| t.id == ticket_id);
    if !on_frontier {
        return Err(anyhow!(
            "ticket '{ticket_id}' is not on the frontier of map '{}' (status: {}) — blocked tickets, fog, and out-of-scope entries cannot be claimed",
            ticket.map,
            ticket.status
        ));
    }
    claims.insert(ticket_id.to_string(), session.to_string());
    save_claims(graph_dir, &claims)?;
    set_status(g, ticket_id, "claimed", None)?;
    Ok(())
}

/// Resolve a claimed (or open) ticket with its decision. The
/// answer becomes part of the generated decisions-so-far.
pub fn resolve_ticket(
    g: &mut Graph,
    graph_dir: &Path,
    ticket_id: &str,
    answer: &str,
) -> Result<()> {
    let ticket = tickets_all(g)
        .into_iter()
        .find(|t| t.id == ticket_id)
        .ok_or_else(|| anyhow!("no map ticket '{ticket_id}'"))?;
    if ticket.role != "ticket" {
        return Err(anyhow!("'{ticket_id}' is not a decision ticket"));
    }
    if ticket.status == "closed" {
        return Err(anyhow!("ticket '{ticket_id}' is already closed"));
    }
    set_status(g, ticket_id, "closed", Some(answer))?;
    let mut claims = load_claims(graph_dir);
    claims.remove(ticket_id);
    save_claims(graph_dir, &claims)?;
    Ok(())
}

fn tickets_all(g: &Graph) -> Vec<MapTicket> {
    g.nodes()
        .iter()
        .filter_map(|n| ticket_from_node(g, n))
        .collect()
}

fn set_status(g: &mut Graph, ticket_id: &str, status: &str, answer: Option<&str>) -> Result<()> {
    let mut node = g
        .node(ticket_id)
        .cloned()
        .ok_or_else(|| anyhow!("no node '{ticket_id}'"))?;
    node.attrs["status"] = json!(status);
    if let Some(a) = answer {
        node.attrs["answer"] = json!(a);
    }
    g.add_node(node)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oah-map-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn map_frontier_claims_and_generated_decisions() {
        let dir = tmp();
        let mut g = Graph::open_at(&dir).unwrap();
        create_map(&mut g, "auth", "Ship the new auth flow").unwrap();
        assert!(create_map(&mut g, "auth", "again").is_err());
        let t1 = add_ticket(&mut g, "auth", "research", "AFK", "Which IdP?", &[]).unwrap();
        let t2 = add_ticket(
            &mut g,
            "auth",
            "task",
            "HITL",
            "Pick session storage",
            std::slice::from_ref(&t1),
        )
        .unwrap();
        let fog = add_fog(&mut g, "auth", "Something about mobile SSO").unwrap();
        add_out_of_scope(&mut g, "auth", "Rewriting the user service").unwrap();

        // Frontier: only t1. Fog and out-of-scope never appear.
        let f = frontier(&g, "auth");
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].id, t1);
        // Blocked ticket and fog cannot be claimed.
        assert!(claim_ticket(&mut g, &dir, &t2, "s1").is_err());
        assert!(claim_ticket(&mut g, &dir, &fog, "s1").is_err());
        // Claim t1; a second session cannot take it.
        claim_ticket(&mut g, &dir, &t1, "s1").unwrap();
        assert!(claim_ticket(&mut g, &dir, &t1, "s2").is_err());
        // Resolve it: the decision is generated, t2 unblocks.
        resolve_ticket(&mut g, &dir, &t1, "Okta, per the platform team").unwrap();
        let decisions = decisions_so_far(&g, "auth");
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].1, "Okta, per the platform team");
        let f = frontier(&g, "auth");
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].id, t2);
        let rendered = render_map(&g, "auth");
        assert!(rendered.contains("decisions so far (1)"));
        assert!(rendered.contains("out of scope"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn map_validation_errors() {
        let dir = tmp();
        let mut g = Graph::open_at(&dir).unwrap();
        assert!(add_ticket(&mut g, "nope", "task", "HITL", "q", &[]).is_err());
        create_map(&mut g, "m", "dest").unwrap();
        assert!(add_ticket(&mut g, "m", "bogus-type", "HITL", "q", &[]).is_err());
        assert!(add_ticket(&mut g, "m", "task", "SIDEWAYS", "q", &[]).is_err());
        assert!(add_ticket(&mut g, "m", "task", "HITL", "q", &["map:m:ticket:99".into()]).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
