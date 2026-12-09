# Autonomous mode — `oah auto`: run until done, or until only a human can move

The user's directive, in his words: *"Harness should automatically
start agents, sub agents, parallel agents until the task given is
completed. It should not stop until it cannot move forward without
seeking next steps from the human."*

`oah orchestrate` is a single pass: plan → build → test → review →
ship, and a blocked gate ends the run NOT SHIPPED. Nothing retries,
nothing replans, and a failed worker is the end of the story.
Autonomous mode is the driver that keeps going: it plans the work
as a task graph, spawns parallel agents for independent subtasks,
integrates the results, replans around failures, verifies
completion against evidence — and repeats until the task is
*verifiably* done, a human is genuinely required, or a configured
cap stops it honestly.

## Entry points

```bash
oah auto "Refactor the auth module and make the tests pass"
oah auto "…" --check "cargo test"        # a check command is the completion evidence
oah auto "…" --max-rounds 6 --max-attempts 2 --max-wall-secs 1800
oah auto --resume <session file>         # pick a paused run up again
oah run --until-done "…"                 # the same driver, from `run`
/auto <task>                             # inside `oah chat`
```

Autonomy is opt-in per run. `oah run`, `oah chat`, `oah loop`,
and `oah orchestrate` behave exactly as before; `auto` is a new
command (plus the `--until-done` alias on `run`, and `/auto` in
chat, which starts the same driver as a nested run).

## Where it lives, and why

Following the codebase's own split (`looping.rs` holds the loop's
state and stop taxonomy; `cmd_loop` in `main.rs` drives agents):

- **`src/autonomous.rs`** — everything that needs no agent: the
  caps, the persisted run state (the task graph + per-track
  status/attempts + the pending human ask), the readiness and
  stop decisions, and the final summary rendering.
- **`cmd_auto` in `src/main.rs`** — the driver: it builds agents
  through the same `setup()` / `phase_agent()` path orchestrate
  uses and drives the state machine.

What is reused, not reinvented:

| Piece | Reused from |
|---|---|
| Task graph (tracks, `blocked_by`, frontier, validation) | `orchestrator::SwarmPlan` / `Track` / `ready_indices` / `frontier_report` |
| Planning | the orchestrate planner agent + `extract_swarm_plan` |
| Workers | one executor-phase coordinator + `Agent::run_delegated` — the swarm's fan-out machinery (subagent caps, depth rules, delegation log, per-subtask router picks when `[models] mode = "router"`) |
| Write-scope enforcement | `ToolRegistry::clone_with_scope` over the tracks' declared ownership, as in the swarm build |
| Verification (checks) | `verify::verify` over `[[checks]]` (canary + vacuous-pass rules), or `looping::run_check` for `--check` |
| Verification (critic) | fresh-context verifier agents on the verifier role ending in `VERDICT: PASS` / `VERDICT: BLOCK` — the swarm verifier pattern |
| Human stops | `humanwait.rs`: a worker's `waiting_human` stop is recovered from its trace meta; the auto session records a `human_wait` event, and resume goes through the same panel/`resolve_pending_wait` machinery as run/chat |
| Budgets | `looping::LoopBudget` — one budget across the whole run; each wave's agents are built with what remains (`setup_with_budgets`) |
| Recording | one trace per run (status + `auto` meta + `human_wait` meta), so lessons, the outcomes ledger, and the artifact bundle treat an auto run exactly like any other run |

## How a run works

1. **Caps banner.** Before any model spend, the run prints its
   leash: `running until done; caps: rounds ≤ N · per-track
   attempts ≤ M · token budget … · cost budget … · wall clock …`.
2. **Plan.** The planner agent (read-only) decomposes the task
   into a swarm plan: tracks with `blocked_by` edges and declared
   file ownership. If the planner emits no valid plan, the whole
   task becomes a single track — the run proceeds rather than
   dying on a formatting miss. The auto planner is instructed to
   *decide*: ordinary in-scope questions are settled by recorded
   assumptions, never returned as blocking open questions —
   stopping to ask "what next?" is exactly what this mode exists
   to avoid.
3. **Waves.** The ready frontier (blockers all done) runs
   concurrently, one delegated worker per track, exactly like the
   swarm build. After each wave the frontier is recomputed.
4. **Failures are retried, then replanned.** A worker that stops
   without completing costs its track one attempt and the track is
   retried with a changed approach: the retry prompt carries the
   previous attempt's stop reason and output, and instructs a
   different approach (in router mode each retry is also a fresh
   delegation, so the router re-picks the model for it). Attempts
   are bounded per track (`max_track_attempts`).
5. **Verify.** When every track is done, completion is *proven*,
   never taken from the lead's word:
   - if `--check "<cmd>"` was given, it must exit 0;
   - if `[[checks]]` are configured, `oah verify` must pass;
   - otherwise a fresh-context verifier agent reviews the
     combined track outputs against the original task text and
     must end with `VERDICT: PASS`.
   A `BLOCK` (or a failing check) produces **gaps**: the planner
   replans with the gap text, the delta tracks are merged in
   (new tracks appended; a redone track keeps its attempt count,
   so verification cannot loop a track forever), and the run
   continues into the next round. If replanning yields no usable
   plan, the gap text itself becomes one fix-up track.
6. **Stop — only for a real reason** (below).

## The three honest stops

- **`completed`** — verification passed. Exit 0. This is the only
  success, and it is never declared on a worker's or the lead's
  say-so: there is always a check result or a verifier verdict
  behind it.
- **`waiting_human`** — the run genuinely cannot move forward
  without the human. Four asks, all recorded in the run state and
  in the trace's `human_wait` meta (so the artifact bundle and
  the outcomes ledger carry them like any `waiting_human` run):
  - a worker's step hit an out-of-band human action (the
    `humanwait.rs` case — an interactive sign-in);
  - a track is itself a human-only procedure (`human_only: true`
    in the plan) — no worker is ever spawned for it;
  - a worker was denied a human-only action at the gate and the
    track cannot complete without it — a denial is a block, never
    something to route around;
  - a track exhausted its attempts and no alternative path
    exists — the human must decide (give guidance, change the
    scope, or drop the track).
  Independent branches always finish first: the driver keeps
  running every track that can still progress and stops on the
  blocked branch only when nothing else can move.
- **cap stop** — a configured cap was hit: rounds, the run's
  token/cost budget, or the wall clock. The final status names
  the cap and states plainly that the task is **NOT complete**.

A human-directed scope cut at resume (dropping a track) ends as
`incomplete`, never `completed`: the report lists what was
dropped and what it stranded.

## Caps

| Cap | Flag | `[auto]` config | Default |
|---|---|---|---|
| Rounds (plan/build/verify cycles) | `--max-rounds` | `max_rounds` | 8 |
| Attempts per track | `--max-attempts` | `max_track_attempts` | 3 |
| Wall clock (seconds, per invocation) | `--max-wall-secs` | `max_wall_secs` | 3600 |
| Token budget (whole run) | `--budget-tokens` | — (run budget) | `token_budget` from config/flags |
| Cost budget (whole run) | `--budget-cost` | — (run budget) | `cost_budget_usd` from config/flags |

A configured 0 for rounds/attempts/wall is a hard error, never an
infinite loop (the loop-mode rule). The wall clock is checked at
wave and round boundaries — a wave already in flight is not
interrupted mid-step, the same honesty as team stops. Cost
follows the harness rule: when a model's price is unknown the
total cost is unknown and a cost cap cannot be enforced against
it — the summary says so rather than pretending.

The caps are also stated to the models working the run — the
planner and each worker get the real limits once, in plain
words (`AutoCaps::model_note`), so they can plan inside them.
Deliberately not a countdown: nothing re-states shrinking
remainders mid-run. A visible-but-shrinking budget teaches a
model to rush, hand off early, or quit; the caps themselves are
enforced by the harness whether or not the model tracks them.

## Harness issues

A failure can be the environment's fault, not the work's: a
file the run was told exists does not, a credential is dead, a
tool fails without saying why, an MCP server cannot be
reached, the provider call itself errors. An unattended run
has no one watching it hit these, so `auto` records them on
the run state as they are classified
(`autonomous::classify_harness_issue` — conservative: only
failure text that names the environment earns a kind) and the
end-of-run summary lists them under "harness issue", separate
from the tracks' own failures. They persist in
`<session>.auto.json` (`harness_issues`), deduplicated — a
worker retrying into the same broken environment records the
problem once. Interactive sign-in blocks are not duplicated
here: they already surface as the run's human ask.

Across runs, `oah issues` gathers them: it scans the sessions
directory for auto state files and lists every recorded issue
grouped by session, newest first — kind, track, round and the
one-line detail — so "the environment keeps breaking at night"
is one command, not a folder of state files. Read-only.

## Tool-output index

Auto runs attach the session tool-output index by default
(`src/toolindex.rs`): every tool result the run's agents
produce is appended to `<session>.toolindex.jsonl`, and the
agents get a `search_outputs` tool to find an earlier output
by keyword instead of re-running the command that made it.
Long unattended runs are where outputs scroll out of context
first, so the index is on here unless `--no-tool-index` (or
`[context] tool_index = false`) says otherwise. run/chat
attach the same index only when asked (`--tool-index`).

## State and resume

The run's state lives beside its session file as
`<session>.auto.json` (written after every transition, temp-file
+ rename): the task, the plan, per-track status/attempts/last
output, the round, accumulated spend, every verification record,
any harness issues, and the pending ask when stopped. The session file itself is a
normal oah session (planner and replanner conversations append
to it; workers and the verifier work through their traces; a
step-level wait records the standard `human_wait` event).

```bash
oah auto --resume <session file>
```

Resume is a human-facing command (like `oah chat --resume`): it
shows what the run is waiting on and reads the answer from the
terminal. Per ask kind:

- **Step block** — the existing resume path: on *done*, the
  blocked command is retried through the registry (gate, budgets,
  sandbox all apply); then the track re-runs with its attempt
  count reset — the human intervened, so the failure count starts
  over. *skip* marks the step skipped and the track re-runs;
  *abort* ends the run.
- **Human-only track** — *done* = "I did it" (the track is marked
  complete, recorded as completed by the human); *skip* drops the
  track; *abort* ends the run.
- **Gate denial / exhausted track** — *done* = "try again" (the
  track re-runs, attempts reset — e.g. after the human did the
  gated action themselves); *skip* drops the track; *abort* ends
  the run.

Dropping a track strands its dependents; the run finishes
everything else and ends `incomplete`, listing the dropped work
under "what remains". A run stopped by a cap can also be
resumed: caps are re-read from flags/config at resume, so raising
a cap and resuming continues the same run. A `completed` run
refuses to resume (there is nothing to continue).

## Safety invariants (unchanged)

- The human-only gate still gates every spawned agent; a denial
  becomes a human ask, never a workaround.
- Sandbox and write-scope enforcement apply to workers exactly
  as in the swarm build (declared ownership is enforced in the
  tool layer when the plan declares any).
- Secrets rules are untouched: no new credential paths; the
  harness still never runs an interactive login itself.
- Every agent run inside `auto` is an ordinary run for hooks,
  traces, lessons, and outcomes.

## Deliberately NOT built

- **No daemon / scheduler mode.** `oah auto` is a foreground
  process, like `oah loop`; run it under your own supervisor for
  overnight work.
- **No team agents inside auto.** The swarm's delegated workers
  are the parallel unit (same machinery the orchestrator uses).
  Persistent named teams are a chat/run feature; auto's tracks
  are one-shot by design, and track state — not agent identity —
  is what resume restores.
- **No mid-wave interruption for the wall clock.** Caps land at
  boundaries; a long provider call is not killed mid-flight.
- **The two-axis review is not the default critic.** Auto has no
  build contract or single diff to review by default, so the
  swarm-verifier pattern (fresh context, `VERDICT:` line, gaps
  enumerated for the replan) is the critic step; configured
  `[[checks]]` remain the stronger evidence whenever they exist.
- **No cross-process live steering.** While an auto run is going,
  there is no mailbox to nudge it; the surfaces are its stderr
  narration, its session/state files, and its final report.
