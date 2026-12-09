//! Self-improvement lessons: a minimal, honest learning loop.
//!
//! The pattern echoes PRECEPT-style continual learning at the
//! smallest scale that stays truthful: hard signals already in a
//! run's trace become *candidate* lessons by deterministic
//! extraction (template text from trace facts — never a free-form
//! model summary), and a candidate becomes *established* only when
//! a LATER run supplies positive confirming evidence. Established
//! lessons — and only established ones — are injected into future
//! system prompts (`oah learn` shows the store).
//!
//! Signal types and their promotion rules (see docs/DISCOVERY.md):
//!
//! - `check_fix` — a check failed, then passed after a fix.
//!   Promoted when the same check later passes with no preceding
//!   failure in that run (a first-try pass).
//! - `critic_block` — the critic returned `VERDICT: BLOCK`.
//!   Promoted when a later run of the same task id ends with a
//!   critic PASS.
//! - `eval_failure` — an eval failed. Promoted when a later eval
//!   of the same task id passes.
//! - `gate_denial` — the human-only gate blocked an action.
//!   Candidate-only, forever: "the pattern was not attempted
//!   again" is the absence of evidence, not positive evidence,
//!   so nothing can honestly promote it. The lesson still records
//!   the blocked pattern for the user to see in `oah learn`.
//! - `scope_violation` — a run changed files outside its
//!   declared ownership (the surgical gate, `crate::surgical`).
//!   Promoted when a later run of the same task id is measured
//!   with zero out-of-scope files.
//!
//! Storage: `lessons.jsonl` in the oah data dir, next to the
//! sessions and memory stores, plus `check_failures.jsonl` — the
//! observation log the check_fix lifecycle runs on (a failure in
//! an earlier run, fixed in a later one, still produces the
//! lesson).
//!
//! Memory hygiene (the rules that keep the store honest as it
//! grows):
//!
//! - **A lesson is a record of evidence, not an instruction.**
//!   Nothing a single run was *told* to do becomes a lesson:
//!   candidates are derived only from hard trace signals
//!   (checks, verdicts, gate denials, measured scope), never
//!   from the run's task text or a one-off order. A one-off
//!   order is a decision for that run; only evidence confirmed
//!   by a later run earns a standing rule.
//! - **Corrections land in place.** When new evidence for the
//!   same (kind, key) carries different text, a *candidate*'s
//!   text is corrected on the same lesson — never stored as a
//!   second, conflicting lesson. An established lesson is never
//!   re-texted: its text is what later runs confirmed.
//! - **Provenance is kept.** Every lesson records its `origin`
//!   (which run mode and task produced it) alongside its
//!   evidence refs, so a reader can tell where a lesson came
//!   from before trusting it.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

use crate::eval::EvalVerdict;
use crate::trace::{Span, Trace};

/// Lesson lifecycle states. Only `Established` lessons are ever
/// injected into a system prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LessonStatus {
    Candidate,
    Established,
}

/// What an established lesson should BECOME (the retro engine,
/// from chief-of-staff via the skill review): a lesson that only
/// lives in prompts decays; a lesson with a disposition turns
/// into a guardrail, a standard, a pointer, or a pruning flag.
/// Proposed deterministically at promotion (see
/// `propose_disposition`), confirmed/applied by the user through
/// `oah learn --apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disposition {
    pub kind: DispositionKind,
    pub status: DispositionStatus,
    /// What was done / where it landed (the check name, the
    /// standards file, the pending-pointer path).
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispositionKind {
    /// Become a [[checks]] entry in oah.toml — applied only
    /// after the new guardrail passes the canary self-test and
    /// executes non-vacuously.
    Check,
    /// Be appended to the standards file the two-axis review's
    /// Standards axis reads.
    Standard,
    /// Become a one-line pointer in AGENTS.md — PREPARED only:
    /// AGENTS.md is written through the human-only gate path,
    /// never silently by the harness.
    Pointer,
    /// Flagged for pruning in `oah discover`'s hygiene report —
    /// the lesson (or the steering it points at) is sediment.
    Prune,
}

impl DispositionKind {
    pub fn label(&self) -> &'static str {
        match self {
            DispositionKind::Check => "check",
            DispositionKind::Standard => "standard",
            DispositionKind::Pointer => "pointer",
            DispositionKind::Prune => "prune",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispositionStatus {
    /// Proposed at promotion; waiting for `oah learn --apply`.
    Proposed,
    /// Applied and verified (for checks: canary + execution).
    Applied,
    /// Prepared but deliberately NOT landed (pointers: the
    /// human-only gate path owns AGENTS.md).
    Prepared,
}

/// The deterministic disposition proposal for a lesson kind,
/// made at promotion. `gate_denial` never promotes, so it never
/// gets one; unknown kinds get none rather than a guess.
pub fn propose_disposition(lesson_kind: &str) -> Option<Disposition> {
    let kind = match lesson_kind {
        "check_fix" | "eval_failure" | "diagnosis" => DispositionKind::Check,
        "critic_block" | "scope_violation" => DispositionKind::Standard,
        _ => return None,
    };
    Some(Disposition {
        kind,
        status: DispositionStatus::Proposed,
        detail: String::new(),
    })
}

/// One lesson: a template sentence derived from trace facts, the
/// evidence that produced it, and its lifecycle state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lesson {
    pub id: String,
    /// Signal type: `check_fix` | `critic_block` | `gate_denial`
    /// | `eval_failure`.
    pub kind: String,
    /// The signal key the lesson is matched on for promotion: the
    /// check name, the task id, or the gate pattern.
    pub key: String,
    pub text: String,
    /// Trace refs (`trace:<trace_id>`) that produced or confirmed
    /// this lesson, in order.
    pub evidence: Vec<String>,
    /// Provenance: which run mode and task produced the lesson
    /// (e.g. "auto run of 'fix the build'", "diagnose run").
    /// Empty for lessons stored before origins were recorded.
    #[serde(default)]
    pub origin: String,
    pub status: LessonStatus,
    pub created: f64,
    pub last_confirmed: Option<f64>,
    /// The retro disposition, proposed at promotion (older
    /// lessons and candidates carry none).
    #[serde(default)]
    pub disposition: Option<Disposition>,
}

/// One observed check failure, kept so a fix in a LATER run can
/// still produce (and later promote) a `check_fix` lesson.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CheckFailure {
    check_key: String,
    trace_ref: String,
    error: String,
    at: f64,
    fixed_by: Option<String>,
}

/// What one `capture` call changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureReport {
    pub new_lessons: Vec<String>,
    pub promoted: Vec<String>,
    /// Candidates whose text new evidence corrected in place
    /// (the lesson id), instead of a duplicate being stored.
    pub corrected: Vec<String>,
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Where a trace came from, for lesson provenance: the run
/// mode (from the trace meta the drivers stamp) and the task
/// it was running.
fn trace_origin(trace: &Trace) -> String {
    let mode = if trace.meta.get("auto").is_some() {
        "auto run"
    } else if trace.meta.get("loop_id").is_some() {
        "loop run"
    } else if trace.meta.get("team").is_some() {
        "team run"
    } else {
        "run"
    };
    format!("{mode} of '{}'", trace.task_id)
}

/// The lessons store: two JSONL files in one directory.
pub struct LessonStore {
    dir: PathBuf,
    lessons: Vec<Lesson>,
    failures: Vec<CheckFailure>,
}

/// The default lessons directory: the oah data dir, next to the
/// sessions dir and the memory store.
pub fn default_lessons_dir() -> Result<PathBuf> {
    let dir = crate::paths::data_dir()
        .ok_or_else(|| anyhow::anyhow!("no data directory"))?
        .join("oah");
    Ok(dir)
}

impl LessonStore {
    /// Open the store in the default data dir.
    pub fn open() -> Result<Self> {
        Self::open_at(&default_lessons_dir()?)
    }

    /// Open (or create) the store in `dir`.
    pub fn open_at(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating lessons dir {}", dir.display()))?;
        Ok(LessonStore {
            dir: dir.to_path_buf(),
            lessons: read_jsonl(&dir.join("lessons.jsonl"))?,
            failures: read_jsonl(&dir.join("check_failures.jsonl"))?,
        })
    }

    pub fn lessons(&self) -> &[Lesson] {
        &self.lessons
    }

    /// The directory this store persists to (the disposition
    /// apply path writes `standards.md` here).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Record a disposition outcome on a lesson (used by
    /// `oah learn --apply` after the disposition's own
    /// verification passed). Errors for an unknown lesson id.
    pub fn set_disposition(&mut self, lesson_id: &str, disposition: Disposition) -> Result<()> {
        let lesson = self
            .lessons
            .iter_mut()
            .find(|l| l.id == lesson_id)
            .ok_or_else(|| anyhow::anyhow!("no lesson with id '{lesson_id}'"))?;
        lesson.disposition = Some(disposition);
        self.save()
    }

    /// Established lessons whose disposition flags them for
    /// pruning (surfaced in `oah discover`'s hygiene report).
    pub fn prune_flagged(&self) -> Vec<&Lesson> {
        self.lessons
            .iter()
            .filter(|l| l.status == LessonStatus::Established)
            .filter(|l| {
                l.disposition
                    .as_ref()
                    .map(|d| d.kind == DispositionKind::Prune)
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Established lessons, most recently confirmed first.
    pub fn established(&self) -> Vec<&Lesson> {
        let mut out: Vec<&Lesson> = self
            .lessons
            .iter()
            .filter(|l| l.status == LessonStatus::Established)
            .collect();
        out.sort_by(|a, b| {
            b.last_confirmed
                .unwrap_or(b.created)
                .partial_cmp(&a.last_confirmed.unwrap_or(a.created))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        out
    }

    /// The "Lessons from past runs" system-prompt section:
    /// established lessons only, at most `max_lessons`, bounded to
    /// `max_chars` total (a lesson that does not fit is skipped,
    /// never cut mid-sentence). `None` when nothing is established.
    pub fn prompt_section(&self, max_lessons: usize, max_chars: usize) -> Option<String> {
        let established = self.established();
        if established.is_empty() {
            return None;
        }
        let header = "Lessons from past runs (each was confirmed by a later run; apply them when relevant):";
        let mut out = String::from(header);
        let mut used = 0;
        for lesson in established {
            if used >= max_lessons {
                break;
            }
            let line = format!("\n- {}", lesson.text);
            if out.chars().count() + line.chars().count() > max_chars {
                continue;
            }
            out.push_str(&line);
            used += 1;
        }
        if used == 0 {
            return None;
        }
        Some(out)
    }

    /// Derive candidate lessons from one finished run's trace (and
    /// its eval verdict, when the caller graded the run), and
    /// promote existing candidates this trace positively confirms.
    /// Persists before returning.
    pub fn capture(
        &mut self,
        trace: &Trace,
        eval: Option<&EvalVerdict>,
    ) -> Result<CaptureReport> {
        let trace_ref = format!("trace:{}", trace.trace_id);
        let origin = trace_origin(trace);
        let mut report = CaptureReport::default();

        // --- check observations (spans + loop meta) ---
        let observations = check_observations(trace);
        let mut failed_this_trace: Vec<String> = Vec::new();
        for obs in &observations {
            if !obs.passed {
                failed_this_trace.push(obs.key.clone());
                if !self
                    .failures
                    .iter()
                    .any(|f| f.check_key == obs.key && f.trace_ref == trace_ref)
                {
                    self.failures.push(CheckFailure {
                        check_key: obs.key.clone(),
                        trace_ref: trace_ref.clone(),
                        error: obs.error_line.clone(),
                        at: now(),
                        fixed_by: None,
                    });
                }
            }
        }
        for obs in &observations {
            if !obs.passed {
                continue;
            }
            let had_failure = failed_this_trace.contains(&obs.key)
                || self
                    .failures
                    .iter()
                    .any(|f| f.check_key == obs.key && f.fixed_by.is_none());
            if had_failure {
                // A fix: consume the open failure(s) and record
                // (or extend) the candidate. This pass is NOT
                // promotion evidence — it is the fix itself.
                let error_line = self
                    .failures
                    .iter()
                    .rev()
                    .find(|f| f.check_key == obs.key)
                    .map(|f| f.error.clone())
                    .unwrap_or_default();
                for f in self.failures.iter_mut().filter(|f| f.check_key == obs.key) {
                    if f.fixed_by.is_none() {
                        f.fixed_by = Some(trace_ref.clone());
                    }
                }
                failed_this_trace.retain(|k| k != &obs.key);
                let text = if error_line.is_empty() {
                    format!(
                        "Check '{}' failed and then passed after a fix in the same effort; when it fails, inspect the failure and repair the cause rather than re-running blindly.",
                        obs.key
                    )
                } else {
                    format!(
                        "Check '{}' failed with \"{}\" and then passed after a fix; when it fails this way, repair the cause rather than re-running blindly.",
                        obs.key, error_line
                    )
                };
                self.upsert_lesson("check_fix", &obs.key, text, &trace_ref, &origin, &mut report);
            } else if let Some(text) = self.promote("check_fix", &obs.key, &trace_ref) {
                report.promoted.push(text);
            }
        }

        // --- critic observations ---
        if let Some(verdict) = critic_verdict(trace) {
            match verdict {
                CriticOutcome::Block(reason) => {
                    let text = if reason.is_empty() {
                        format!(
                            "The critic blocked the run of '{}'; address the critic's objection before considering similar work done.",
                            trace.task_id
                        )
                    } else {
                        format!(
                            "The critic blocked the run of '{}': {}. Address this objection before considering similar work done.",
                            trace.task_id, reason
                        )
                    };
                    self.upsert_lesson("critic_block", &trace.task_id, text, &trace_ref, &origin, &mut report);
                }
                CriticOutcome::Pass => {
                    if let Some(text) = self.promote("critic_block", &trace.task_id, &trace_ref) {
                        report.promoted.push(text);
                    }
                }
            }
        }

        // --- human-only gate denials (candidate-only, see header) ---
        for (subject, pattern) in gate_denials(trace) {
            let text = format!(
                "The human-only gate blocks '{pattern}' (attempted: {subject}). Do not attempt actions matching this pattern; they require a human."
            );
            self.upsert_lesson("gate_denial", &pattern, text, &trace_ref, &origin, &mut report);
        }

        // --- surgical scope (trace meta `out_of_scope_files`,
        // set by verify / orchestrate when ownership was declared;
        // an absent key means scope was never measured, which is
        // neither a violation nor promotion evidence) ---
        if let Some(files) = trace.meta.get("out_of_scope_files").and_then(|v| v.as_array()) {
            let names: Vec<String> = files
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            if names.is_empty() {
                if let Some(text) = self.promote("scope_violation", &trace.task_id, &trace_ref) {
                    report.promoted.push(text);
                }
            } else {
                let text = format!(
                    "The run of '{}' changed files outside its declared ownership: {}. Stay inside the declared ownership; widen the contract instead of silently taking more scope.",
                    trace.task_id,
                    names.join(", ")
                );
                self.upsert_lesson("scope_violation", &trace.task_id, text, &trace_ref, &origin, &mut report);
            }
        }

        // --- eval outcome ---
        let eval_outcome = match eval {
            Some(v) => Some((v.passed, v.resolved, v.total)),
            None => eval_outcome_from_trace(trace),
        };
        if let Some((passed, resolved, total)) = eval_outcome {
            if passed {
                if let Some(text) = self.promote("eval_failure", &trace.task_id, &trace_ref) {
                    report.promoted.push(text);
                }
            } else {
                let text = format!(
                    "The run of '{}' failed its eval ({resolved}/{total} resolved); treat this task shape as error-prone and verify the result independently.",
                    trace.task_id
                );
                self.upsert_lesson("eval_failure", &trace.task_id, text, &trace_ref, &origin, &mut report);
            }
        }

        self.save()?;
        Ok(report)
    }

    /// Add a candidate lesson from outside the trace-capture
    /// path (`oah diagnose` records its winning hypothesis this
    /// way), or extend the evidence of the existing lesson for
    /// the same (kind, key). Re-adding with different text
    /// corrects a *candidate*'s text in place — never a second,
    /// conflicting lesson; an established lesson is never
    /// demoted or re-texted. `origin` records provenance (which
    /// run mode produced it). Returns true when a new candidate
    /// was created.
    pub fn add_candidate(
        &mut self,
        kind: &str,
        key: &str,
        text: &str,
        evidence_ref: &str,
        origin: &str,
    ) -> Result<bool> {
        if let Some(existing) = self
            .lessons
            .iter_mut()
            .find(|l| l.kind == kind && l.key == key)
        {
            let mut changed = false;
            if !existing.evidence.iter().any(|e| e == evidence_ref) {
                existing.evidence.push(evidence_ref.to_string());
                changed = true;
            }
            if existing.status == LessonStatus::Candidate && existing.text != text {
                existing.text = text.to_string();
                changed = true;
            }
            if changed {
                self.save()?;
            }
            return Ok(false);
        }
        self.lessons.push(Lesson {
            id: uuid::Uuid::new_v4().simple().to_string()[..16].to_string(),
            kind: kind.to_string(),
            key: key.to_string(),
            text: text.to_string(),
            evidence: vec![evidence_ref.to_string()],
            origin: origin.to_string(),
            status: LessonStatus::Candidate,
            created: now(),
            last_confirmed: None,
            disposition: None,
        });
        self.save()?;
        Ok(true)
    }

    /// Promote an existing candidate on genuinely new evidence —
    /// a ref the lesson does not already carry (the run that
    /// created a candidate cannot also confirm it). Returns the
    /// lesson text when a promotion happened.
    pub fn confirm_candidate(
        &mut self,
        kind: &str,
        key: &str,
        evidence_ref: &str,
    ) -> Result<Option<String>> {
        let promoted = self.promote(kind, key, evidence_ref);
        if promoted.is_some() {
            self.save()?;
        }
        Ok(promoted)
    }

    /// Add a candidate lesson, or extend the evidence of the
    /// existing lesson for the same (kind, key) — correcting a
    /// candidate's text in place when the new evidence carries
    /// different text. An established lesson is never demoted
    /// or re-texted.
    fn upsert_lesson(
        &mut self,
        kind: &str,
        key: &str,
        text: String,
        trace_ref: &str,
        origin: &str,
        report: &mut CaptureReport,
    ) {
        if let Some(existing) = self
            .lessons
            .iter_mut()
            .find(|l| l.kind == kind && l.key == key)
        {
            if !existing.evidence.iter().any(|e| e == trace_ref) {
                existing.evidence.push(trace_ref.to_string());
            }
            // Correct in place: new evidence for the same
            // (kind, key) carrying different text replaces a
            // *candidate*'s text on the same lesson — never a
            // second, conflicting lesson. An established lesson
            // keeps its text: that text is what later runs
            // confirmed.
            if existing.status == LessonStatus::Candidate && existing.text != text {
                existing.text = text;
                report.corrected.push(existing.id.clone());
            }
            return;
        }
        let lesson = Lesson {
            id: uuid::Uuid::new_v4().simple().to_string()[..16].to_string(),
            kind: kind.to_string(),
            key: key.to_string(),
            text,
            evidence: vec![trace_ref.to_string()],
            origin: origin.to_string(),
            status: LessonStatus::Candidate,
            created: now(),
            last_confirmed: None,
            disposition: None,
        };
        report.new_lessons.push(format!("{} [{}]", lesson.text, lesson.kind));
        self.lessons.push(lesson);
    }

    /// Promote the candidate for (kind, key) when `trace_ref` is
    /// genuinely new evidence (a ref already in the lesson's
    /// evidence — e.g. the run that created it — cannot confirm
    /// it). Returns the lesson text when a promotion happened.
    fn promote(&mut self, kind: &str, key: &str, trace_ref: &str) -> Option<String> {
        let lesson = self
            .lessons
            .iter_mut()
            .find(|l| l.kind == kind && l.key == key && l.status == LessonStatus::Candidate)?;
        if lesson.evidence.iter().any(|e| e == trace_ref) {
            return None;
        }
        lesson.status = LessonStatus::Established;
        lesson.evidence.push(trace_ref.to_string());
        lesson.last_confirmed = Some(now());
        // Promotion proposes the retro disposition (deterministic
        // per kind); the user confirms/applies it via oah learn.
        if lesson.disposition.is_none() {
            lesson.disposition = propose_disposition(&lesson.kind);
        }
        Some(lesson.text.clone())
    }

    fn save(&self) -> Result<()> {
        write_jsonl(&self.dir.join("lessons.jsonl"), &self.lessons)?;
        write_jsonl(&self.dir.join("check_failures.jsonl"), &self.failures)?;
        Ok(())
    }
}

fn read_jsonl<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        out.push(
            serde_json::from_str(line)
                .with_context(|| format!("parsing a line of {}", path.display()))?,
        );
    }
    Ok(out)
}

fn write_jsonl<T: Serialize>(path: &Path, rows: &[T]) -> Result<()> {
    let mut text = String::new();
    for row in rows {
        text.push_str(&serde_json::to_string(row)?);
        text.push('\n');
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

// ---------------------------------------------------------------------------
// Trace signal extraction (deterministic; no model involved)
// ---------------------------------------------------------------------------

pub(crate) struct CheckObs {
    pub(crate) key: String,
    pub(crate) passed: bool,
    pub(crate) error_line: String,
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().chars().take(200).collect()
}

/// Check observations from a trace: verify/check spans (the same
/// rule the graph extractor uses — a `tool`/`other` span whose
/// name mentions verify or check; the check's own name comes from
/// `inputs.check` when the span carries it, as `oah verify`
/// traces do), plus a loop run's check result from its trace meta.
pub(crate) fn check_observations(trace: &Trace) -> Vec<CheckObs> {
    fn walk(span: &Span, out: &mut Vec<CheckObs>) {
        let lower = span.name.to_lowercase();
        if (span.kind == "tool" || span.kind == "other")
            && (lower.contains("verify") || lower.contains("check"))
        {
            let key = span
                .inputs
                .get("check")
                .and_then(|c| c.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| span.name.clone());
            out.push(CheckObs {
                key,
                passed: span.error.is_none(),
                error_line: span.error.as_deref().map(first_line).unwrap_or_default(),
            });
        }
        for child in &span.children {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    for span in &trace.spans {
        walk(span, &mut out);
    }
    if let Some(passed) = trace.meta.get("loop_check_passed").and_then(|v| v.as_bool()) {
        let desc = trace
            .meta
            .get("loop_check")
            .and_then(|v| v.as_str())
            .unwrap_or("loop check");
        out.push(CheckObs {
            key: format!("loop: {desc}"),
            passed,
            error_line: if passed {
                String::new()
            } else {
                "loop check did not pass".to_string()
            },
        });
    }
    out
}

pub(crate) enum CriticOutcome {
    Block(String),
    Pass,
}

/// The critic's verdict in a trace, if a critic ran: the critic
/// span (`llm`/`critic`) whose output contains `VERDICT: BLOCK`
/// (with the reason stated on that line) or `VERDICT: PASS` —
/// the same markers the agent loop itself reads.
pub(crate) fn critic_verdict(trace: &Trace) -> Option<CriticOutcome> {
    fn walk(span: &Span) -> Option<CriticOutcome> {
        if span.kind == "llm" && span.name == "critic" {
            let text = match &span.outputs {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let upper = text.to_uppercase();
            if upper.contains("VERDICT: BLOCK") {
                let idx = upper.find("VERDICT: BLOCK").unwrap();
                let after = &text[idx + "VERDICT: BLOCK".len()..];
                let reason: String = after
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_start_matches(|c| c == ':' || c == '-' || c == '—' || c == '–' || c == ' ')
                    .chars()
                    .take(200)
                    .collect();
                return Some(CriticOutcome::Block(reason));
            }
            if upper.contains("VERDICT: PASS") {
                return Some(CriticOutcome::Pass);
            }
        }
        for child in &span.children {
            if let Some(v) = walk(child) {
                return Some(v);
            }
        }
        None
    }
    for span in &trace.spans {
        if let Some(v) = walk(span) {
            return Some(v);
        }
    }
    None
}

/// Human-only gate denials in a trace: (subject, pattern) pairs
/// parsed from the registry's denial text, which tool spans carry
/// in their error/output when the gate blocks a call.
fn gate_denials(trace: &Trace) -> Vec<(String, String)> {
    fn scan_text(text: &str, out: &mut Vec<(String, String)>) {
        let marker = "human-only action blocked: '";
        let mut rest = text;
        while let Some(start) = rest.find(marker) {
            let after = &rest[start + marker.len()..];
            let Some(sep) = after.find("' matches human-only pattern '") else {
                break;
            };
            let subject = &after[..sep];
            let after_pat = &after[sep + "' matches human-only pattern '".len()..];
            let Some(end) = after_pat.find('\'') else { break };
            let pattern = &after_pat[..end];
            let pair = (subject.to_string(), pattern.to_string());
            if !out.contains(&pair) {
                out.push(pair);
            }
            rest = &after_pat[end..];
        }
    }
    fn walk(span: &Span, out: &mut Vec<(String, String)>) {
        if let Some(e) = &span.error {
            scan_text(e, out);
        }
        if let Value::String(s) = &span.outputs {
            scan_text(s, out);
        }
        for child in &span.children {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    for span in &trace.spans {
        walk(span, &mut out);
    }
    out
}

/// An eval outcome recorded inside the trace itself (the `eval`
/// span `eval::eval_span` appends), for captures that were not
/// handed the verdict directly.
pub(crate) fn eval_outcome_from_trace(trace: &Trace) -> Option<(bool, u32, u32)> {
    fn walk(span: &Span) -> Option<(bool, u32, u32)> {
        if span.name == "eval" {
            if let Some(passed) = span.meta.get("passed").and_then(|v| v.as_bool()) {
                let resolved = span.meta.get("resolved").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                let total = span.meta.get("total").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                return Some((passed, resolved, total));
            }
        }
        for child in &span.children {
            if let Some(v) = walk(child) {
                return Some(v);
            }
        }
        None
    }
    for span in &trace.spans {
        if let Some(v) = walk(span) {
            return Some(v);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{Span, TraceBuilder};
    use serde_json::json;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oah-lessons-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn trace(task: &str, spans: Vec<Span>) -> Trace {
        let mut b = TraceBuilder::new(task, "test-model");
        for s in spans {
            b.push(s);
        }
        b.finish("completed", json!("done"), false)
    }

    fn check_span(name: &str, error: Option<&str>) -> Span {
        let mut s = Span::new("tool", "bash");
        s.name = format!("verify: {name}");
        s.inputs = json!({"check": name});
        s.error = error.map(|e| e.to_string());
        s
    }

    #[test]
    fn scope_violation_lifecycle() {
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        let mut t1 = trace("task-scope", vec![]);
        t1.meta["out_of_scope_files"] = json!(["src/unrelated.rs"]);
        let report = store.capture(&t1, None).unwrap();
        assert_eq!(report.new_lessons.len(), 1);
        let lesson = &store.lessons()[0];
        assert_eq!(lesson.kind, "scope_violation");
        assert_eq!(lesson.status, LessonStatus::Candidate);
        // A later run of the same task, measured clean, promotes it.
        let mut t2 = trace("task-scope", vec![]);
        t2.meta["out_of_scope_files"] = json!([]);
        let report = store.capture(&t2, None).unwrap();
        assert_eq!(report.promoted.len(), 1);
        assert_eq!(store.lessons()[0].status, LessonStatus::Established);
        // A trace with no scope measurement is not evidence either way.
        let mut store2 = LessonStore::open_at(&tmp()).unwrap();
        let t3 = trace("task-scope", vec![]);
        let report = store2.capture(&t3, None).unwrap();
        assert!(report.new_lessons.is_empty() && report.promoted.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn promotion_proposes_a_disposition() {
        // Deterministic per kind.
        assert_eq!(
            propose_disposition("check_fix").unwrap().kind,
            DispositionKind::Check
        );
        assert_eq!(
            propose_disposition("diagnosis").unwrap().kind,
            DispositionKind::Check
        );
        assert_eq!(
            propose_disposition("critic_block").unwrap().kind,
            DispositionKind::Standard
        );
        assert_eq!(
            propose_disposition("scope_violation").unwrap().kind,
            DispositionKind::Standard
        );
        assert!(propose_disposition("gate_denial").is_none());
        assert!(propose_disposition("mystery").is_none());

        // A promoted lesson carries the proposal; set_disposition
        // persists an applied outcome; prune flagging reads it.
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        let mut t1 = trace("task-d", vec![]);
        t1.meta["out_of_scope_files"] = json!(["src/x.rs"]);
        store.capture(&t1, None).unwrap();
        let mut t2 = trace("task-d", vec![]);
        t2.meta["out_of_scope_files"] = json!([]);
        store.capture(&t2, None).unwrap();
        let lesson = store.lessons()[0].clone();
        assert_eq!(lesson.status, LessonStatus::Established);
        let d = lesson.disposition.clone().unwrap();
        assert_eq!(d.kind, DispositionKind::Standard);
        assert_eq!(d.status, DispositionStatus::Proposed);
        let id = lesson.id.clone();
        store
            .set_disposition(
                &id,
                Disposition {
                    kind: DispositionKind::Prune,
                    status: DispositionStatus::Proposed,
                    detail: String::new(),
                },
            )
            .unwrap();
        assert_eq!(store.prune_flagged().len(), 1);
        assert!(store.set_disposition("nope", d.clone()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn check_fix_lifecycle_candidate_then_established() {
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        // Run 1: the check fails, then passes after a fix.
        let t1 = trace(
            "task-a",
            vec![
                check_span("cargo test", Some("error[E0308]: mismatched types")),
                check_span("cargo test", None),
            ],
        );
        let r = store.capture(&t1, None).unwrap();
        assert_eq!(r.new_lessons.len(), 1, "{r:?}");
        assert!(r.promoted.is_empty(), "the fixing pass must not promote its own lesson");
        assert_eq!(store.lessons().len(), 1);
        let lesson = &store.lessons()[0];
        assert_eq!(lesson.status, LessonStatus::Candidate);
        assert!(lesson.text.contains("cargo test"), "{}", lesson.text);
        assert!(lesson.text.contains("mismatched types"), "{}", lesson.text);
        // Candidates are never injected.
        assert!(store.prompt_section(5, 1600).is_none());
        // Run 2: the same check passes first-try → established.
        let t2 = trace("task-b", vec![check_span("cargo test", None)]);
        let r = store.capture(&t2, None).unwrap();
        assert_eq!(r.promoted.len(), 1, "{r:?}");
        let lesson = &store.lessons()[0];
        assert_eq!(lesson.status, LessonStatus::Established);
        assert_eq!(lesson.evidence.len(), 2);
        assert!(lesson.last_confirmed.is_some());
        // Now it is injected, bounded.
        let section = store.prompt_section(5, 1600).unwrap();
        assert!(section.contains("Lessons from past runs"));
        assert!(section.contains("cargo test"));
        // Persistence: a fresh store over the same dir sees it.
        let store2 = LessonStore::open_at(&dir).unwrap();
        assert_eq!(store2.lessons().len(), 1);
        assert_eq!(store2.lessons()[0].status, LessonStatus::Established);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn check_fix_text_is_corrected_in_place_by_new_evidence() {
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        // Run 1: the check fails with one error, then passes.
        let t1 = trace(
            "task-a",
            vec![
                check_span("cargo test", Some("error one: mismatched types")),
                check_span("cargo test", None),
            ],
        );
        store.capture(&t1, None).unwrap();
        assert_eq!(store.lessons().len(), 1);
        let id = store.lessons()[0].id.clone();
        assert!(store.lessons()[0].text.contains("error one"), "{}", store.lessons()[0].text);
        // Provenance: the producing run mode and task are recorded.
        assert_eq!(store.lessons()[0].origin, "run of 'task-a'");
        // Run 2: the same check fails a different way, then passes.
        // The candidate's text is corrected in place — same lesson,
        // no conflicting duplicate.
        let t2 = trace(
            "task-a",
            vec![
                check_span("cargo test", Some("error two: borrow of moved value")),
                check_span("cargo test", None),
            ],
        );
        let r = store.capture(&t2, None).unwrap();
        assert_eq!(r.corrected, vec![id.clone()], "{r:?}");
        assert!(r.new_lessons.is_empty(), "{r:?}");
        assert_eq!(store.lessons().len(), 1);
        let lesson = &store.lessons()[0];
        assert_eq!(lesson.id, id);
        assert!(lesson.text.contains("error two"), "{}", lesson.text);
        assert!(!lesson.text.contains("error one"), "{}", lesson.text);
        // Run 3: a first-try pass promotes it.
        let t3 = trace("task-b", vec![check_span("cargo test", None)]);
        store.capture(&t3, None).unwrap();
        assert_eq!(store.lessons()[0].status, LessonStatus::Established);
        // Run 4: new failure text must NOT re-text an established
        // lesson — its text is what later runs confirmed.
        let t4 = trace(
            "task-a",
            vec![
                check_span("cargo test", Some("error three: cannot find value")),
                check_span("cargo test", None),
            ],
        );
        let r = store.capture(&t4, None).unwrap();
        assert!(r.corrected.is_empty(), "{r:?}");
        assert_eq!(store.lessons().len(), 1);
        assert!(store.lessons()[0].text.contains("error two"), "{}", store.lessons()[0].text);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn add_candidate_corrects_in_place_and_records_origin() {
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        assert!(store
            .add_candidate("diagnosis", "flaky login", "first text", "diagnose:1", "diagnose run")
            .unwrap());
        assert_eq!(store.lessons()[0].origin, "diagnose run");
        // Same (kind, key), different text: corrected in place.
        assert!(!store
            .add_candidate("diagnosis", "flaky login", "second text", "diagnose:2", "diagnose run")
            .unwrap());
        assert_eq!(store.lessons().len(), 1);
        assert_eq!(store.lessons()[0].text, "second text");
        assert_eq!(store.lessons()[0].evidence.len(), 2);
        // Once established, the text is frozen.
        assert!(store
            .confirm_candidate("diagnosis", "flaky login", "diagnose:3")
            .unwrap()
            .is_some());
        assert!(!store
            .add_candidate("diagnosis", "flaky login", "third text", "diagnose:4", "diagnose run")
            .unwrap());
        assert_eq!(store.lessons()[0].text, "second text");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cross_run_fix_creates_lesson() {
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        // Run 1 fails the check and ends; run 2 passes it.
        let t1 = trace("task-a", vec![check_span("lint", Some("3 warnings"))]);
        store.capture(&t1, None).unwrap();
        assert!(store.lessons().is_empty(), "a bare failure is an observation, not a lesson");
        let t2 = trace("task-a", vec![check_span("lint", None)]);
        let r = store.capture(&t2, None).unwrap();
        assert_eq!(r.new_lessons.len(), 1);
        assert_eq!(store.lessons()[0].status, LessonStatus::Candidate);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn critic_block_and_eval_promotion() {
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        let mut critic = Span::new("llm", "critic");
        critic.outputs = json!("VERDICT: BLOCK — the change drops the audit column");
        let t1 = trace("task-x", vec![critic]);
        store.capture(&t1, None).unwrap();
        assert_eq!(store.lessons().len(), 1);
        assert!(store.lessons()[0].text.contains("audit column"), "{}", store.lessons()[0].text);

        let fail = EvalVerdict {
            resolved: 1,
            total: 3,
            dollars_per_resolved: None,
            passed: false,
            raw_output: String::new(),
            evaluator: "test".to_string(),
        };
        let t2 = trace("task-x", vec![]);
        store.capture(&t2, Some(&fail)).unwrap();
        assert_eq!(store.lessons().len(), 2);
        assert!(store.lessons().iter().all(|l| l.status == LessonStatus::Candidate));

        // A later run of the same task: critic PASS + eval pass.
        let mut critic = Span::new("llm", "critic");
        critic.outputs = json!("VERDICT: PASS");
        let pass = EvalVerdict { passed: true, resolved: 3, ..fail.clone() };
        let t3 = trace("task-x", vec![critic]);
        let r = store.capture(&t3, Some(&pass)).unwrap();
        assert_eq!(r.promoted.len(), 2, "{r:?}");
        assert!(store.lessons().iter().all(|l| l.status == LessonStatus::Established));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn gate_denial_is_candidate_only() {
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        let mut span = Span::new("tool", "bash");
        span.error = Some(
            "human-only action blocked: 'git push origin main' matches human-only pattern 'git push'. This action needs a human; it was not executed."
                .to_string(),
        );
        let t1 = trace("task-g", vec![span]);
        store.capture(&t1, None).unwrap();
        assert_eq!(store.lessons().len(), 1);
        let lesson = &store.lessons()[0];
        assert_eq!(lesson.kind, "gate_denial");
        assert_eq!(lesson.key, "git push");
        assert!(lesson.text.contains("git push"));
        // Later runs that simply do not attempt it change nothing.
        let t2 = trace("task-g", vec![]);
        store.capture(&t2, None).unwrap();
        assert_eq!(store.lessons()[0].status, LessonStatus::Candidate);
        assert!(store.prompt_section(5, 1600).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn injection_is_bounded() {
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        for i in 0..8 {
            store.lessons.push(Lesson {
                id: format!("l{i}"),
                kind: "check_fix".to_string(),
                key: format!("check-{i}"),
                text: format!("Lesson number {i} with some text."),
                evidence: vec!["trace:a".to_string()],
                origin: "test".to_string(),
                status: LessonStatus::Established,
                created: i as f64,
                last_confirmed: Some(i as f64),
                disposition: None,
            });
        }
        let section = store.prompt_section(5, 1600).unwrap();
        assert_eq!(section.matches("\n- ").count(), 5, "max 5 lessons: {section}");
        // Most recently confirmed first.
        assert!(section.find("Lesson number 7").unwrap() < section.find("Lesson number 3").unwrap());
        // A tight char budget drops lessons rather than cutting them.
        let section = store.prompt_section(5, 120).unwrap();
        assert!(section.chars().count() <= 120);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn loop_check_meta_is_an_observation() {
        let dir = tmp();
        let mut store = LessonStore::open_at(&dir).unwrap();
        let mut b = TraceBuilder::new("loop-task", "m");
        b.trace.meta["loop_check"] = json!("file exists: out.txt");
        b.trace.meta["loop_check_passed"] = json!(false);
        let t1 = b.finish("completed", json!("x"), false);
        store.capture(&t1, None).unwrap();
        let mut b = TraceBuilder::new("loop-task", "m");
        b.trace.meta["loop_check"] = json!("file exists: out.txt");
        b.trace.meta["loop_check_passed"] = json!(true);
        let t2 = b.finish("completed", json!("x"), false);
        let r = store.capture(&t2, None).unwrap();
        assert_eq!(r.new_lessons.len(), 1);
        assert!(store.lessons()[0].key.contains("loop:"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
