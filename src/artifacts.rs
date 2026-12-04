//! Run artifacts: the human-openable bundle every completed run
//! leaves behind.
//!
//! Traces and session files are machine food. An artifact is
//! the same facts arranged for a person: one directory per run
//! under `<data dir>/oah/artifacts/<trace-id>/` holding
//!
//! - `report.html` — ONE self-contained file (inline CSS, no
//!   external assets) a user can open in any browser;
//! - `report.md` — the same content in Markdown, with the run's
//!   Agent Graph embedded as a Mermaid diagram (GitHub renders
//!   it in place);
//! - `meta.json` — the listing index (id, time, task, model,
//!   outcome) so `oah artifacts` never has to parse reports;
//! - any `.mmd` diagrams the run drew with the `diagram` tool.
//!
//! SECURITY RULE: everything in a trace is untrusted — task
//! text, tool output, and model text can all contain markup.
//! Every string that reaches `report.html` goes through
//! `escape_html`, without exception. The fixture test in this
//! module carries a hostile string through generation and
//! asserts it arrives escaped.
//!
//! Generation is best-effort by contract: the caller treats an
//! error here as a warning on the run outcome, never a run
//! failure. Bundles are bounded (step list, file list, and text
//! sections are capped, with the truncation marked) so a long
//! run cannot leave a huge directory behind.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::diagrams;
use crate::graph;
use crate::lessons::{check_observations, critic_verdict, CriticOutcome};
use crate::trace::{Span, Trace};

/// Caps that keep a bundle small (truncation is always marked).
pub const MAX_STEPS: usize = 200;
pub const MAX_FILES: usize = 100;
pub const MAX_TEXT_CHARS: usize = 4_000;
pub const MAX_TASK_CHARS: usize = 300;

/// One axis of a two-axis review, as the artifact records it
/// (the caller in main.rs converts from `review::ReviewReport`).
#[derive(Debug, Clone, Default)]
pub struct AxisSummary {
    pub verdict: String,
    pub findings: String,
}

/// Extras a caller can attach that are not recoverable from the
/// trace alone: the two-axis review report (orchestrate keeps it
/// in a local) and the surgical scope partition's `incidental`
/// list (traces carry only in/out-of-scope in meta).
#[derive(Debug, Clone, Default)]
pub struct ArtifactExtras {
    pub review: Option<(AxisSummary, AxisSummary)>,
    pub scope_incidental: Vec<String>,
    /// Lessons this run produced/confirmed (text lines), filled
    /// by the caller from the lessons store.
    pub lessons: Vec<String>,
}

/// One step of the run's timeline (flattened spans).
#[derive(Debug, Clone)]
pub struct StepRow {
    pub depth: usize,
    pub kind: String,
    pub name: String,
    pub ok: bool,
    pub has_error: bool,
    pub latency_ms: f64,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

/// The report model: everything the HTML and Markdown renderers
/// share, extracted from one trace. Building it is pure (no IO),
/// which is what the tests exercise.
#[derive(Debug, Clone)]
pub struct RunReport {
    pub trace_id: String,
    pub task: String,
    pub agent: String,
    pub provider: String,
    pub model: String,
    pub status: String,
    pub started_at: f64,
    /// (provider, model, task class, source, reason)
    pub decisions: Vec<(String, String, String, String, String)>,
    pub steps: Vec<StepRow>,
    pub steps_total: usize,
    pub files_touched: Vec<String>,
    /// (check name, passed, first error line)
    pub checks: Vec<(String, bool, String)>,
    /// Single-critic verdict from the trace: "PASS" / "BLOCK — …".
    pub critic: Option<String>,
    pub review: Option<(AxisSummary, AxisSummary)>,
    pub scope: Option<(Vec<String>, Vec<String>, Vec<String>)>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// `None` = the price was unknown (never rendered as $0).
    pub cost_usd: Option<f64>,
    pub final_output: String,
    pub lessons: Vec<String>,
    pub mermaid: String,
    /// For a `waiting_human` run: (blocked command, human
    /// action), from the trace's `human_wait` meta. The bundle
    /// says what the pause needs, not just that it paused.
    pub human_wait: Option<(String, String)>,
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}… [truncated]")
    } else {
        s.to_string()
    }
}

fn flatten(span: &Span, depth: usize, out: &mut Vec<StepRow>) {
    out.push(StepRow {
        depth,
        kind: span.kind.clone(),
        name: span.name.clone(),
        ok: span.error.is_none(),
        has_error: span.error.is_some(),
        latency_ms: span.latency_ms,
        tokens_in: span.tokens_in,
        tokens_out: span.tokens_out,
    });
    for child in &span.children {
        flatten(child, depth + 1, out);
    }
}

fn totals(span: &Span, tin: &mut u64, tout: &mut u64, cost: &mut f64) {
    *tin += span.tokens_in;
    *tout += span.tokens_out;
    *cost += span.cost_usd;
    for child in &span.children {
        totals(child, tin, tout, cost);
    }
}

fn collect_files(span: &Span, out: &mut Vec<String>) {
    if span.kind == "tool" && (span.name == "write" || span.name == "edit") {
        if let Some(p) = span.inputs.get("path").and_then(|v| v.as_str()) {
            if !out.iter().any(|x| x == p) {
                out.push(p.to_string());
            }
        }
    }
    for child in &span.children {
        collect_files(child, out);
    }
}

/// Build the report model from a finished trace (+ extras).
pub fn build_report(trace: &Trace, extras: &ArtifactExtras) -> RunReport {
    let mut steps = Vec::new();
    for span in &trace.spans {
        flatten(span, 0, &mut steps);
    }
    let steps_total = steps.len();
    steps.truncate(MAX_STEPS);

    let (mut tin, mut tout, mut cost) = (0u64, 0u64, 0f64);
    for span in &trace.spans {
        totals(span, &mut tin, &mut tout, &mut cost);
    }
    let cost_unknown = trace
        .meta
        .get("cost_unknown")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut files = Vec::new();
    for span in &trace.spans {
        collect_files(span, &mut files);
    }
    files.truncate(MAX_FILES);

    let decisions = trace
        .meta
        .get("model_decisions")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|d| {
                    let s = |k: &str| d.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    (
                        s("chosen_provider"),
                        s("chosen_model"),
                        s("task_class"),
                        s("source"),
                        truncate_chars(&s("reason"), 500),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let checks = check_observations(trace)
        .into_iter()
        .map(|o| (o.key, o.passed, o.error_line))
        .collect();

    let critic = critic_verdict(trace).map(|v| match v {
        CriticOutcome::Pass => "PASS".to_string(),
        CriticOutcome::Block(reason) => {
            if reason.is_empty() {
                "BLOCK".to_string()
            } else {
                format!("BLOCK — {reason}")
            }
        }
    });

    let meta_files = |key: &str| -> Vec<String> {
        trace
            .meta
            .get(key)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let in_scope = meta_files("in_scope_files");
    let out_scope = meta_files("out_of_scope_files");
    let scope = if in_scope.is_empty() && out_scope.is_empty() && extras.scope_incidental.is_empty()
    {
        None
    } else {
        Some((in_scope, extras.scope_incidental.clone(), out_scope))
    };

    let final_output = match &trace.final_output {
        serde_json::Value::String(s) => truncate_chars(s, MAX_TEXT_CHARS),
        serde_json::Value::Null => String::new(),
        other => truncate_chars(
            &serde_json::to_string_pretty(other).unwrap_or_default(),
            MAX_TEXT_CHARS,
        ),
    };

    let human_wait = trace.meta.get("human_wait").and_then(|hw| {
        let cmd = hw.get("command").and_then(|v| v.as_str())?;
        let act = hw.get("instructions").and_then(|v| v.as_str())?;
        Some((cmd.to_string(), act.to_string()))
    });

    let (nodes, edges) = graph::extract_from_trace(trace);
    RunReport {
        trace_id: trace.trace_id.clone(),
        task: truncate_chars(&trace.task_id, MAX_TASK_CHARS),
        agent: trace.agent.clone(),
        provider: trace
            .meta
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        model: trace.model.clone(),
        status: trace.status.clone(),
        started_at: trace.started_at,
        decisions,
        steps,
        steps_total,
        files_touched: files,
        checks,
        critic,
        review: extras.review.clone(),
        scope,
        tokens_in: tin,
        tokens_out: tout,
        cost_usd: if cost_unknown { None } else { Some(cost) },
        final_output,
        lessons: extras.lessons.clone(),
        mermaid: diagrams::render_mermaid(&nodes, &edges),
        human_wait,
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Escape a string for HTML text/attribute content. EVERY
/// trace-derived string in report.html passes through here.
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Format a unix-seconds timestamp as `YYYY-MM-DD HH:MM:SS UTC`
/// (civil-from-days; no date crate needed).
pub fn fmt_ts(ts: f64) -> String {
    if ts <= 0.0 {
        return "unknown time".to_string();
    }
    let secs = ts as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02} UTC")
}

fn fmt_latency(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{:.1}s", ms / 1000.0)
    } else {
        format!("{:.0}ms", ms)
    }
}

fn cost_line(cost: Option<f64>) -> String {
    match cost {
        Some(c) => format!("${c:.4}"),
        None => "unknown".to_string(),
    }
}

const CSS: &str = "body{font-family:system-ui,-apple-system,'Segoe UI',sans-serif;max-width:62rem;margin:2rem auto;padding:0 1rem;color:#1a1d21;line-height:1.45}h1{font-size:1.5rem}h2{font-size:1.1rem;margin-top:1.8rem;border-bottom:1px solid #ddd;padding-bottom:.3rem}table{border-collapse:collapse;width:100%;margin:.6rem 0}th,td{border:1px solid #d8dce0;padding:.35rem .5rem;text-align:left;vertical-align:top;font-size:.92rem}th{background:#f2f4f6}pre{background:#f6f7f8;border:1px solid #e2e5e8;border-radius:6px;padding:.8rem;overflow-x:auto;white-space:pre-wrap;word-break:break-word}.ok{color:#137333}.bad{color:#b3261e}.chip{display:inline-block;border:1px solid #9aa0a6;border-radius:1rem;padding:.05rem .6rem;font-size:.85rem}code{font-family:ui-monospace,Menlo,Consolas,monospace;font-size:.9em}.meta td:first-child{font-weight:600;width:11rem}";

/// Render the self-contained HTML report. All dynamic strings
/// are escaped (see the module rule).
pub fn render_html(r: &RunReport, diagram_files: &[String]) -> String {
    let e = escape_html;
    let mut h = String::new();
    h.push_str("<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">");
    h.push_str(&format!("<title>oah run {} — {}</title>", e(&r.trace_id), e(&r.task)));
    h.push_str(&format!("<style>{CSS}</style></head><body>\n"));
    h.push_str(&format!("<h1>{}</h1>\n", e(&r.task)));
    h.push_str("<table class=\"meta\">");
    let status_chip = format!(
        "<span class=\"chip {}\">{}</span>",
        if r.status == "completed" { "ok" } else { "bad" },
        e(&r.status)
    );
    for (k, v) in [
        ("run", e(&r.trace_id)),
        ("when", e(&fmt_ts(r.started_at))),
        ("agent", e(&r.agent)),
        ("model", e(&format!("{}/{}", r.provider, r.model))),
        ("outcome", status_chip),
        (
            "tokens",
            e(&format!("{} in / {} out", r.tokens_in, r.tokens_out)),
        ),
        ("cost", e(&cost_line(r.cost_usd))),
    ] {
        h.push_str(&format!("<tr><td>{k}</td><td>{v}</td></tr>"));
    }
    h.push_str("</table>\n");

    if let Some((command, action)) = &r.human_wait {
        h.push_str(&format!(
            "<h2>Waiting on a human</h2><p>This run is paused, not failed. A step is blocked on an action only a human can take.</p><table class=\"meta\"><tr><td>blocked command</td><td><code>{}</code></td></tr><tr><td>human action</td><td><code>{}</code></td></tr></table>\n",
            e(command),
            e(action)
        ));
    }

    if !r.decisions.is_empty() {
        h.push_str("<h2>Model decisions</h2><table><tr><th>provider</th><th>model</th><th>class</th><th>source</th><th>reason</th></tr>");
        for (p, m, c, s, why) in &r.decisions {
            h.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                e(p),
                e(m),
                e(c),
                e(s),
                e(why)
            ));
        }
        h.push_str("</table>\n");
    }

    if !r.final_output.is_empty() {
        h.push_str(&format!("<h2>Result</h2><pre>{}</pre>\n", e(&r.final_output)));
    }

    h.push_str("<h2>Steps</h2><table><tr><th>step</th><th>kind</th><th>status</th><th>elapsed</th><th>tokens</th></tr>");
    for (i, s) in r.steps.iter().enumerate() {
        let indent = "&nbsp;&nbsp;".repeat(s.depth);
        let (cls, word) = if s.has_error {
            ("bad", "error")
        } else {
            ("ok", "ok")
        };
        h.push_str(&format!(
            "<tr><td>{}{}</td><td>{}</td><td class=\"{cls}\">{word}</td><td>{}</td><td>{}/{}</td></tr>",
            indent,
            e(&s.name),
            e(&s.kind),
            e(&fmt_latency(s.latency_ms)),
            s.tokens_in,
            s.tokens_out
        ));
        let _ = i;
    }
    h.push_str("</table>");
    if r.steps_total > r.steps.len() {
        h.push_str(&format!(
            "<p>… {} more step(s) truncated.</p>",
            r.steps_total - r.steps.len()
        ));
    }
    h.push('\n');

    if !r.files_touched.is_empty() {
        h.push_str("<h2>Files written or edited</h2><ul>");
        for f in &r.files_touched {
            h.push_str(&format!("<li><code>{}</code></li>", e(f)));
        }
        h.push_str("</ul>\n");
    }

    if let Some((ins, inc, outs)) = &r.scope {
        h.push_str("<h2>Surgical scope</h2><table><tr><th>partition</th><th>files</th></tr>");
        for (name, files) in [("in scope", ins), ("incidental", inc), ("out of scope", outs)] {
            h.push_str(&format!(
                "<tr><td>{name}</td><td>{}</td></tr>",
                e(&files.join(", "))
            ));
        }
        h.push_str("</table>\n");
    }

    if !r.checks.is_empty() {
        h.push_str("<h2>Checks</h2><table><tr><th>check</th><th>result</th><th>detail</th></tr>");
        for (name, passed, err) in &r.checks {
            let (cls, word) = if *passed {
                ("ok", "pass")
            } else {
                ("bad", "FAIL")
            };
            h.push_str(&format!(
                "<tr><td>{}</td><td class=\"{cls}\">{word}</td><td>{}</td></tr>",
                e(name),
                e(err)
            ));
        }
        h.push_str("</table>\n");
    }

    if r.critic.is_some() || r.review.is_some() {
        h.push_str("<h2>Review</h2>");
        if let Some(c) = &r.critic {
            h.push_str(&format!("<p>critic: <strong>{}</strong></p>", e(c)));
        }
        if let Some((std_axis, spec_axis)) = &r.review {
            for (name, axis) in [("Standards", std_axis), ("Spec", spec_axis)] {
                h.push_str(&format!(
                    "<h3>{name} axis — {}</h3><pre>{}</pre>",
                    e(&axis.verdict),
                    e(&truncate_chars(&axis.findings, MAX_TEXT_CHARS))
                ));
            }
        }
        h.push('\n');
    }

    if !r.lessons.is_empty() {
        h.push_str("<h2>Lessons from this run</h2><ul>");
        for l in &r.lessons {
            h.push_str(&format!("<li>{}</li>", e(l)));
        }
        h.push_str("</ul>\n");
    }

    if !diagram_files.is_empty() {
        h.push_str("<h2>Diagrams</h2><ul>");
        for f in diagram_files {
            h.push_str(&format!(
                "<li><a href=\"{}\">{}</a> (Mermaid source)</li>",
                e(f),
                e(f)
            ));
        }
        h.push_str("</ul>\n");
    }

    h.push_str("<p><small>Generated by OpenAgentHarness. The run graph (Mermaid) is in report.md.</small></p>");
    h.push_str("</body></html>\n");
    h
}

/// Render the Markdown report (same content; the graph is a
/// Mermaid block GitHub renders in place).
pub fn render_markdown(r: &RunReport, diagram_files: &[String]) -> String {
    let mut m = String::new();
    m.push_str(&format!("# {}\n\n", r.task));
    m.push_str(&format!(
        "- run: `{}`\n- when: {}\n- agent: {}\n- model: `{}/{}`\n- outcome: **{}**\n- tokens: {} in / {} out\n- cost: {}\n",
        r.trace_id,
        fmt_ts(r.started_at),
        r.agent,
        r.provider,
        r.model,
        r.status,
        r.tokens_in,
        r.tokens_out,
        cost_line(r.cost_usd)
    ));
    if !r.decisions.is_empty() {
        m.push_str("\n## Model decisions\n\n| provider | model | class | source | reason |\n|---|---|---|---|---|\n");
        for (p, mo, c, s, why) in &r.decisions {
            let cell = |x: &str| x.replace('|', "\\|").replace('\n', " ");
            m.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                cell(p),
                cell(mo),
                cell(c),
                cell(s),
                cell(why)
            ));
        }
    }
    if let Some((command, action)) = &r.human_wait {
        m.push_str(&format!(
            "\n## Waiting on a human\n\nThis run is paused, not failed. A step is blocked on an action only a human can take.\n\n- blocked command: `{command}`\n- human action: `{action}`\n- resume: `oah sessions resume <n>` (or `oah chat --resume <session file>`) — the blocked command is retried once the human has acted.\n"
        ));
    }
    if !r.final_output.is_empty() {
        m.push_str(&format!("\n## Result\n\n{}\n", r.final_output));
    }
    m.push_str("\n## Run graph\n\n```mermaid\n");
    m.push_str(&r.mermaid);
    m.push_str("```\n");
    m.push_str("\n## Steps\n\n| step | kind | status | elapsed | tokens in/out |\n|---|---|---|---|---|\n");
    for s in &r.steps {
        m.push_str(&format!(
            "| {}{} | {} | {} | {} | {}/{} |\n",
            "  ".repeat(s.depth),
            s.name.replace('|', "\\|"),
            s.kind,
            if s.has_error { "error" } else { "ok" },
            fmt_latency(s.latency_ms),
            s.tokens_in,
            s.tokens_out
        ));
    }
    if r.steps_total > r.steps.len() {
        m.push_str(&format!(
            "\n_… {} more step(s) truncated._\n",
            r.steps_total - r.steps.len()
        ));
    }
    if !r.files_touched.is_empty() {
        m.push_str("\n## Files written or edited\n\n");
        for f in &r.files_touched {
            m.push_str(&format!("- `{f}`\n"));
        }
    }
    if let Some((ins, inc, outs)) = &r.scope {
        m.push_str("\n## Surgical scope\n\n");
        for (name, files) in [("in scope", ins), ("incidental", inc), ("out of scope", outs)] {
            m.push_str(&format!("- **{name}**: {}\n", files.join(", ")));
        }
    }
    if !r.checks.is_empty() {
        m.push_str("\n## Checks\n\n| check | result | detail |\n|---|---|---|\n");
        for (name, passed, err) in &r.checks {
            m.push_str(&format!(
                "| {} | {} | {} |\n",
                name.replace('|', "\\|"),
                if *passed { "pass" } else { "FAIL" },
                err.replace('|', "\\|")
            ));
        }
    }
    if r.critic.is_some() || r.review.is_some() {
        m.push_str("\n## Review\n\n");
        if let Some(c) = &r.critic {
            m.push_str(&format!("- critic: **{c}**\n"));
        }
        if let Some((std_axis, spec_axis)) = &r.review {
            for (name, axis) in [("Standards", std_axis), ("Spec", spec_axis)] {
                m.push_str(&format!(
                    "\n### {name} axis — {}\n\n{}\n",
                    axis.verdict,
                    truncate_chars(&axis.findings, MAX_TEXT_CHARS)
                ));
            }
        }
    }
    if !r.lessons.is_empty() {
        m.push_str("\n## Lessons from this run\n\n");
        for l in &r.lessons {
            m.push_str(&format!("- {l}\n"));
        }
    }
    if !diagram_files.is_empty() {
        m.push_str("\n## Diagrams\n\n");
        for f in diagram_files {
            m.push_str(&format!("- [{f}]({f}) (Mermaid source)\n"));
        }
    }
    m
}

// ---------------------------------------------------------------------------
// Bundle IO
// ---------------------------------------------------------------------------

/// The bundle index entry (`meta.json` in each bundle dir).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleMeta {
    pub id: String,
    pub started_at: f64,
    pub task: String,
    pub provider: String,
    pub model: String,
    pub status: String,
    /// For a `waiting_human` bundle: the blocked command and the
    /// human action that unblocks it. Absent otherwise (and
    /// defaulted when reading older bundles).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_action: Option<String>,
}

/// The artifacts root: `<data dir>/oah/artifacts`.
pub fn artifacts_root() -> Result<PathBuf> {
    let dir = crate::paths::data_dir()
        .ok_or_else(|| anyhow::anyhow!("no data directory"))?
        .join("oah")
        .join("artifacts");
    Ok(dir)
}

/// Write one run's bundle under `root/<trace-id>/`. Returns the
/// bundle directory. Diagrams the run drew are copied in.
pub fn generate_at(root: &Path, trace: &Trace, extras: &ArtifactExtras) -> Result<PathBuf> {
    let report = build_report(trace, extras);
    let dir = root.join(&trace.trace_id);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating artifact dir {}", dir.display()))?;
    let diagrams = diagrams::collect_run_diagrams(trace, &dir);
    std::fs::write(dir.join("report.html"), render_html(&report, &diagrams))?;
    std::fs::write(dir.join("report.md"), render_markdown(&report, &diagrams))?;
    let meta = BundleMeta {
        id: trace.trace_id.clone(),
        started_at: trace.started_at,
        task: report.task.clone(),
        provider: report.provider.clone(),
        model: report.model.clone(),
        status: report.status.clone(),
        blocked_command: report.human_wait.as_ref().map(|(c, _)| c.clone()),
        human_action: report.human_wait.as_ref().map(|(_, a)| a.clone()),
    };
    std::fs::write(dir.join("meta.json"), serde_json::to_string_pretty(&meta)?)?;
    Ok(dir)
}

/// Generate into the default artifacts root.
pub fn generate(trace: &Trace, extras: &ArtifactExtras) -> Result<PathBuf> {
    generate_at(&artifacts_root()?, trace, extras)
}

/// List bundles under `root`, newest first. A bundle whose
/// meta.json is missing/corrupt still lists (from its dir name).
pub fn list_bundles(root: &Path) -> Vec<(BundleMeta, PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let meta = std::fs::read_to_string(path.join("meta.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<BundleMeta>(&t).ok())
            .unwrap_or(BundleMeta {
                id: name.clone(),
                started_at: 0.0,
                task: String::new(),
                provider: String::new(),
                model: String::new(),
                status: String::new(),
                blocked_command: None,
                human_action: None,
            });
        out.push((meta, path));
    }
    out.sort_by(|a, b| {
        b.0.started_at
            .partial_cmp(&a.0.started_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// Find a bundle dir by exact id, or by unique id prefix.
pub fn find_bundle(root: &Path, id: &str) -> Option<PathBuf> {
    let exact = root.join(id);
    if exact.is_dir() {
        return Some(exact);
    }
    let mut matches: Vec<PathBuf> = list_bundles(root)
        .into_iter()
        .map(|(_, p)| p)
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with(id))
                .unwrap_or(false)
        })
        .collect();
    if matches.len() == 1 {
        matches.pop()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{Span, TraceBuilder};
    use serde_json::json;

    const HOSTILE: &str = "<script>alert(\"x\")</script> & <img src=x onerror=alert(1)>";

    fn fixture_trace() -> Trace {
        let mut b = TraceBuilder::new(HOSTILE, "fake-1");
        b.trace.meta["provider"] = json!("fake");
        b.trace.meta["model_decisions"] = json!([{
            "chosen_provider": "fake", "chosen_model": "fake-1",
            "task_class": "code", "source": "router",
            "reason": format!("picked because {HOSTILE}")
        }]);
        let mut tool = Span::new("tool", "write");
        tool.inputs = json!({"path": "src/evil.rs"});
        tool.latency_ms = 12.0;
        b.push(tool);
        let mut llm = Span::new("llm", "llm");
        llm.tokens_in = 100;
        llm.tokens_out = 50;
        llm.cost_usd = 0.25;
        b.push(llm);
        let mut check = Span::new("tool", "verify");
        check.inputs = json!({"check": "cargo test"});
        check.error = Some("1 failed".to_string());
        b.push(check);
        b.finish("completed", json!(HOSTILE), false)
    }

    #[test]
    fn html_escapes_all_trace_content() {
        let trace = fixture_trace();
        let report = build_report(&trace, &ArtifactExtras::default());
        let html = render_html(&report, &[]);
        assert!(!html.contains("<script"), "raw hostile markup leaked: {html}");
        assert!(!html.contains("<img"), "raw hostile markup leaked: {html}");
        assert!(html.contains("&lt;script&gt;"), "escaped form missing: {html}");
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"), "{html}");
        // The escaped task still identifies the run.
        assert!(html.contains("<td>run</td>"), "{html}");
        assert!(html.contains(&trace.trace_id), "{html}");
    }

    #[test]
    fn report_extracts_the_facts() {
        let trace = fixture_trace();
        let r = build_report(&trace, &ArtifactExtras::default());
        assert_eq!(r.model, "fake-1");
        assert_eq!(r.provider, "fake");
        assert_eq!(r.decisions.len(), 1);
        assert_eq!(r.decisions[0].2, "code");
        assert_eq!(r.files_touched, vec!["src/evil.rs".to_string()]);
        assert_eq!(r.checks.len(), 1);
        assert!(!r.checks[0].1, "the failed verify span is a failed check");
        assert_eq!(r.tokens_in, 100);
        assert_eq!(r.tokens_out, 50);
        assert_eq!(r.cost_usd, Some(0.25));
        assert!(r.mermaid.starts_with("flowchart TD"), "{}", r.mermaid);
        assert_eq!(r.steps.len(), 3);
    }

    #[test]
    fn unknown_cost_stays_unknown() {
        let b = TraceBuilder::new("t", "m");
        let trace = b.finish("completed", json!("x"), true);
        let r = build_report(&trace, &ArtifactExtras::default());
        assert_eq!(r.cost_usd, None);
        let md = render_markdown(&r, &[]);
        assert!(md.contains("cost: unknown"), "{md}");
    }

    #[test]
    fn generate_writes_a_bundle() {
        let root = std::env::temp_dir().join(format!("oah-artifacts-{}", uuid::Uuid::new_v4()));
        let trace = fixture_trace();
        let dir = generate_at(&root, &trace, &ArtifactExtras::default()).unwrap();
        assert!(dir.join("report.html").exists());
        assert!(dir.join("report.md").exists());
        assert!(dir.join("meta.json").exists());
        let md = std::fs::read_to_string(dir.join("report.md")).unwrap();
        assert!(md.contains("```mermaid"), "{md}");
        let bundles = list_bundles(&root);
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].0.id, trace.trace_id);
        assert_eq!(find_bundle(&root, &trace.trace_id), Some(dir.clone()));
        // Prefix lookup works too.
        assert_eq!(
            find_bundle(&root, &trace.trace_id[..6]),
            Some(dir.clone())
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn fmt_ts_known_values() {
        // 2026-12-03 19:04:05 UTC = unix 1796324645.
        let s = fmt_ts(1_796_324_645.0);
        assert_eq!(s, "2026-12-03 19:04:05 UTC", "{s}");
        assert!(s.ends_with("UTC"), "{s}");
        assert_eq!(fmt_ts(0.0), "unknown time");
    }
}
