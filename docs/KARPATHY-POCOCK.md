# The Karpathy/Pocock milestone

What OpenAgentHarness took from two skill collections the user
shared on 2026-12-03 — Andrej Karpathy's guidelines skill
(multica-ai/andrej-karpathy-skills) and Matt Pocock's 40-skill
workflow collection (mattpocock/skills) — and how each piece
landed: as a shipped skill, as a core mechanism, or not at all.
The full review that specified this milestone is
`skill-review-2026-12-03.md` in the user's workspace.

## Licensing and attribution

- **Pocock collection: MIT** (© 2026 Matt Pocock). Skill text
  under `skills/` adapted from it carries an attribution header
  in the file.
- **Karpathy collection: no LICENSE file.** Nothing was copied.
  `skills/coding-discipline` is original text written for this
  project that implements the same four principles, with the
  idea source credited in the file.

## Part A — seven built-in skills (`skills/`)

| Skill | Source | Notes |
|---|---|---|
| `coding-discipline` | Karpathy's four principles | Original text (no license upstream): think before coding, simplicity first, surgical changes, goal-driven execution. |
| `codebase-design` | Pocock (MIT) | Deep-module vocabulary — module/interface/depth/seam/adapter, the deletion test, design-it-twice — with `DEEPENING.md` and `DESIGN-IT-TWICE.md` companions. |
| `diagnosing-bugs` | Pocock (MIT) | Red-capable loop first, minimise, falsifiable hypotheses, `[DEBUG-xxxx]` tagged instrumentation, regression test at a correct seam, cleanup checklist. Ships the HITL loop template script. Mechanized in core as `oah diagnose` (Part B1). |
| `domain-modeling` | Pocock (MIT) | `GLOSSARY.md` + `docs/adr/` lazy file convention, inline term capture, the three-condition ADR gate; format companions included. |
| `improve-codebase-architecture` | Pocock (MIT) | Git-log hot spots first, deletion test, temp-dir HTML report (nothing lands in the repo), rejection→ADR offer. Marked `disable-model-invocation: true` — user-invoked only (Part C). |
| `pr` | Pocock (MIT) | PR body discipline: smallest visual, before/after evidence, one-way/two-way door + blast radius. Credits Dex Horthy's show-me for the evidence idea, as upstream does. |
| `tdd` | Pocock (MIT) | Tests at pre-agreed seams only, vertical slices, the three anti-patterns (implementation-coupled, tautological, horizontal slicing); `tests.md` + `mocking.md` companions. |

An eighth shipped skill, `release-check`, predates the
milestone. A test pins all shipped skills parsing and
discovering through the normal catalog path.

## Part B — five core adaptations

### B1. `oah diagnose` + loop preflight (`src/diagnose.rs`, `src/looping.rs`)

The diagnosing-bugs discipline as a workflow, not advice.
`oah loop --check` and `oah diagnose` share a preflight: the
check runs once before anything is spent and must be RED —
passing (bug absent, or the check cannot catch it) or
unrunnable (reported not-run) refuses the run with exit 2.
The preflight's output seeds loop cycle 1's prompt.
`oah diagnose "<symptom>" --check "<cmd>"` then runs one agent
under the phased prompt (minimise → hypothesise → instrument
with a per-run `[DEBUG-xxxx]` tag → fix → cleanup) and verifies
harness-side: the check re-runs and must pass, the tree is
grepped for the tag and it must be gone, hypotheses are parsed
from the reply and recorded in the graph as Task nodes
(`kind = "hypothesis"`) linked to a Failure node, and the
winning hypothesis becomes a lesson candidate (a second
diagnosis of the same symptom promotes it).

### B2. Two-axis critic (`src/review.rs`, `docs/fowler-smells.md`)

Orchestrate's single-build review phase and `oah verify
--review` run two fresh-context agents in parallel on the
verifier role's provider: a **Standards** axis (repo standards
files discovered in-tree — `CODING_STANDARDS.md`,
`CONTRIBUTING.md`, `AGENTS.md`, `.oah/standards.md`, plus the
lessons standards file — over the shipped Fowler smell
baseline; repo overrides baseline; smells must carry a stated
cost in this change) and a **Spec** axis (the BuildContract;
missing/creep/wrong findings quoting contract lines). The axes
are reported side by side and recorded as separate graph
Check→Verdict pairs — never merged. The ship gate requires
both axes to have run and passed: `critic_passed` is
`Some(true)` only then, `Some(false)` on a block, `None` when
an axis never ran (including "no spec available", recorded
honestly). Swarm builds keep their per-track verifiers.

### B3. Lessons dispositions (`src/lessons.rs`)

An established lesson carries a disposition, proposed
deterministically at promotion: check_fix / eval_failure /
diagnosis → **check**; critic_block / scope_violation →
**standard**. `oah learn` shows dispositions; `oah learn
--apply <id>` lands them under per-kind honesty rules:

- **check** — appends a `[[checks]]` entry to `./oah.toml`;
  marked applied ONLY after the verify canary self-test passes
  and the new check actually executes (failure rolls the entry
  back out).
- **standard** — appends the lesson to `standards.md` in the
  lessons dir, which the Standards axis reads (B2).
- **pointer** — PREPARED into `./.oah/pending-pointers.md`;
  never written into AGENTS.md itself (steering files change
  through the human-only gate path).
- **prune** — a flag surfaced in `oah discover`'s hygiene
  report; pruning is a human edit.

Graph: `NodeType::Lesson` (a marked oah extension, like
Discovery before it); established lessons are recorded at
capture, and an applied disposition adds a Provenance edge to
the Artifact it produced.

### B4. Surgical gate (`src/surgical.rs`)

Verify and orchestrate partition the working tree's diff into
in-scope / incidental / out-of-scope against declared
ownership (contract ownership, swarm tracks' `owned_files`,
`--owned` entries; exact paths, directory prefixes, `*`
globs). Lockfiles count as incidental only when they ride
along with an in-scope change. `oah verify --contract/--owned`
prints the partition; `[verify] surgical = "fail"` makes
out-of-scope changes a gate (default report-only). The outcome
rides in trace meta as `out_of_scope_files`, and the lessons
loop derives `scope_violation` candidates from it.

### B5. Frontier engine (`src/orchestrator.rs`, `src/team.rs`, `src/grill.rs`, `src/map.rs`)

Blocking edges everywhere work happens. SwarmPlan tracks gain
`blocked_by` + `human_only` (validation hard-errors on
duplicate names, unknown/self blockers, and cycles); the swarm
scheduler runs the ready frontier in waves and recomputes
after each wave. A worker the human-only gate stopped marks
its track human-blocked — surfaced in the frontier report,
never retried; declared human-only tracks are never spawned.
Team board tasks gain `blocked_by_list` (ids): add refuses
unknown ids, claim refuses while any blocker is not Done.

On top of the engine:

- **`/grill <topic>`** in `oah chat` — the model proposes a
  decision tree (validated like a swarm plan); rounds ask the
  whole frontier at once, each question with its recommended
  answer attached (Enter accepts); `fact` decisions are
  delegated to subagent runs, never asked. When the frontier
  empties, the settled tree is written as
  `./grill-<slug>-contract.md`, a BuildContract file.
- **`oah map`** — wayfinder maps as named graph subgraphs:
  a destination node, typed decision tickets
  (research/prototype/grilling/task; HITL/AFK), fog nodes
  (named, unschedulable), out-of-scope nodes (never on the
  frontier). Decisions-so-far is GENERATED from closed
  tickets. Claims are one ticket per session
  (`map-claims.json` beside the graph); claiming refuses
  blocked, fog, and out-of-scope tickets. A map has no build
  verb — when its frontier empties it hands off to a contract.

## Part C — small items

- **Planner assumption-surfacing** — the orchestrate planner
  ends with a `{"assumptions": [...], "open_questions": [...]}`
  block; assumptions print with the plan, and non-empty open
  questions (contract or planner) block the Plan→Build gate
  with exit 2. BuildContract gains `## Testing decisions` and
  `## Out of scope` sections, validated present-or-explicitly-
  empty under `orchestrate --require-spec` (a `(none)` item is
  explicitly empty; a bare heading is not).
- **Gate handoff wizard** (`src/wizard.rs`,
  `assets/wizard-template.sh`) — a loop/orchestrate run that
  stops on a human-only block whose remainder is a procedure
  emits a staged bash wizard from the FIXED template (embedded,
  never model-edited; the run fills only the stages and the
  resume command). Generated wizards are `bash -n`-verified
  before being written.
- **Skill invocation modes** — frontmatter
  `disable-model-invocation: true` removes a skill from the
  system-prompt listing while keeping it loadable by name;
  `oah skills lint` checks description trigger branches,
  completion-criteria presence, and listing/body duplication.
  `oah discover` reports steering-file hygiene (oversize,
  repeated lines, very long lines) plus prune-flagged lessons.
- **Memory discipline** — memory records gain optional
  `supersedes` links and commit refs ("write history, not the
  present"); search excludes superseded records, and
  `oah graph check` flags graph memory nodes that cite
  superseded claims.

## Honest limits and deferrals

- **Team completion has no surgical gate.** Team agents do not
  declare per-task file ownership anywhere (board tasks carry
  titles, not owned files), so there is nothing honest to
  partition a team diff against. The surgical gate covers
  verify + orchestrate (single and swarm) where ownership is
  declared. If board tasks gain owned-files, the partition
  plugs in unchanged.
- **Diagnose does not commit.** It prints a ready-to-paste
  commit-message line naming the winning hypothesis. Committing
  is a human act (and may sit behind the human-only gate);
  auto-committing user code was judged a step too far for a
  diagnosis tool.
- **Hypotheses ride the paper's Task node type** (attrs
  `kind = "hypothesis"`) rather than a new NodeType — the
  paper's taxonomy is extended only where a concept has no
  home at all (Discovery, Lesson).
- **Axis agents are cross-family by role resolution**, the
  same guarantee the previous single review had (verifier role
  provider ≠ executor's, unless `--single-model` makes the
  whole run advisory). The axes do not run a second critic over
  each other.
- **`oah map` claims are per-ticket, not per-map-session
  quotas**: a session may hold claims on several maps' tickets;
  the one-ticket rule the review asked for is enforced per
  ticket (a ticket has exactly one claiming session).
- **Wizard stages are the denied subjects**, verbatim. The
  wizard sequences and paces the human's work; it does not
  decompose a denied action into sub-steps (that decomposition
  would be model work, and the template rule forbids
  model-edited wizard bodies).
