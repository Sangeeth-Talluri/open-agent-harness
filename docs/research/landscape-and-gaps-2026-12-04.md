# Landscape and gaps — December 2026 refresh

*Surveyed 2026-12-04. Sources: the harness-engineering literature and
engineering blogs of the past year (vendor engineering posts, the
context-engineering and prompt-caching papers, practitioner
playbooks), the documented feature sets of the leading open-source
and commercial coding-agent harnesses, and this repo's own earlier
surveys ([../LANDSCAPE.md](../LANDSCAPE.md),
[harness-engineering.md](harness-engineering.md)). Claims below were
kept only where at least two independent sources agree, or where a
primary source (official docs, a paper, a shipped feature) states
them directly. Single-source marketing numbers were discarded.
Wording is generic throughout: practices, not people.*

## What the field converged on

1. **Verification before autonomy.** Every published production case
   study has the same core: a fast, deterministic check the agent can
   run itself (tests, build, linters with agent-readable messages),
   an isolated environment per task, deny-by-default permissions, and
   a human approval on merge. Model choice and long instruction files
   matter less than the feedback loop. Harness changes alone, model
   held fixed, moved one public benchmark result from ~53% to ~67% —
   the harness is a first-class performance surface, not plumbing.

2. **Context is a map, not a manual.** A short project guide file
   (~100 lines) acting as a table of contents into versioned docs
   beats a monolithic instruction file; controlled research finds
   oversized context files can *hurt*. Context is assembled
   just-in-time per task, tool output is trimmed before it re-enters
   the window, and durable state lives in files (progress notes,
   plans, specs) rather than in an ever-growing transcript.

3. **Checkpoint / rewind is table stakes.** The leading interactive
   harnesses snapshot the files before each turn and offer a rewind
   that restores code, conversation, or both. The honest limit is
   widely documented: rewind tracks edits made through the harness's
   own file tools; changes made by arbitrary shell commands are not
   tracked, and git remains the real undo.

4. **Plan mode separates thinking from touching.** A read-only mode
   (explore, ask, propose a plan; edits blocked until a human
   approves the plan) is a standard permission mode in the leading
   tools, because jumping straight to code is the most common way an
   agent solves the wrong problem.

5. **Sandbox and approvals are orthogonal axes.** The mature model
   pairs an *approval policy* (what needs a human) with an *OS
   sandbox* (what a command can touch if it runs): Seatbelt profiles
   on macOS, bubblewrap/Landlock/seccomp on Linux, writable roots
   limited to the workspace, network off by default inside the
   sandbox. The reference Rust implementation wraps the shell child,
   not the agent process, hardcodes the sandbox binary path (never
   resolved via `PATH`), and treats "sandbox requested but
   unavailable" as a first-class state rather than silently running
   bare.

6. **Prompt-cache economics dominate agent cost.** Agentic sessions
   resend a growing prefix every turn; providers price cached prefix
   reads at ~10% (explicit-breakpoint systems) to ~50% (automatic
   systems) of the input rate. Measured results across providers:
   roughly 40–80% API cost reduction from deliberate cache placement,
   with break-even after a single reuse at the standard write tier.
   The discipline is: stable content first (system prompt, tool
   schemas), volatile content last, explicit breakpoints where the
   API requires them, and *measure the hit rate* — a byte change
   anywhere before a breakpoint (a timestamp, a reordered tool list)
   silently voids it. One caution from the literature: client-side
   keepalive pings that game cache residency are individually
   rational but an ecosystem externality; a harness should use
   caching honestly, not farm it.

7. **Isolation makes parallelism safe.** Per-agent git worktrees,
   background/async subagents, and fresh-context reviewers are the
   standard scaling pattern; the reviewer who grades the work is
   never the session that produced it.

8. **Mistakes become mechanisms.** The steering loop: every
   recurring failure is converted into a guide (docs, skills), a
   sensor (a check, a lint), or a control (a gate) — captured at
   checkpoints, promoted when it recurs. Recurring "garbage
   collection" passes fight the drift agents compound.

## Where oah already stands (honest)

Already present, in several cases in stronger form than the field
norm (see [../GAPS.md](../GAPS.md)):

- Verification: honest checks with checked-counts and a canary
  self-test, the revert test, `oah loop` run-check-act cycles, a
  two-axis fresh-context review (Standards × Spec, never merged), a
  cross-family critic rule enforced at startup.
- Controls: a configurable human-only gate enforced in the tool
  layer (with separator-normalization against wrapper evasion),
  numeric attempt limits, a same-failure circuit breaker, token/cost
  budgets checked *before* tools run, a spec gate.
- Context: extractive or model-written compaction with checkpoints
  before compaction, `AGENTS.md` loaded as a map with a size bound,
  skills with progressive disclosure (names in the prompt, bodies on
  demand), memory recall ranked failures-first.
- Learning: the lessons loop (candidate → confirmed-by-later-evidence
  → disposition), outcome-fed model routing with the evidence quoted,
  the Agent Graph recording runs, verdicts, and discoveries.
- Isolation & scale: agent teams with per-agent worktrees and
  provisioning records, swarm fan-out with frontier waves,
  phase-scoped tool policies in orchestrate.
- Operations: run artifacts, diagrams, stats, per-push CI on two
  platforms, MCP over stdio + streamable HTTP through the same gate.

## Genuinely missing — and built in this milestone

| # | Gap | Field evidence | Built as |
|---|-----|---------------|----------|
| 1 | **Prompt caching parsed but never requested.** Usage parsing and cache-aware pricing existed, but no request ever set a cache breakpoint, so on the explicit-breakpoint API every turn paid full input price for the whole prefix. | §6 above; the single largest cost lever in the literature. | Cache breakpoints on the Anthropic wire format (system, tools, rolling conversation breakpoint), stable-prefix discipline, cache tokens already priced and reported. |
| 2 | **No file checkpoint / rewind.** Sessions resume, and orchestrate checkpoints *messages* before compaction, but a user could not undo a run's file edits without git. | §3; a headline feature of the leading interactive harnesses. | Per-turn file checkpoints (pre-edit snapshots taken in the tool layer) + `oah rewind` and chat `/rewind`, restoring files and, in chat, the conversation. Shell-command changes are untracked — stated plainly, same as the field's reference behaviour. |
| 3 | **No OS sandbox for shell commands.** The README said it outright: "Not a sandbox." The gate decides *whether* a command runs; nothing bounded *what it can touch* if it does. | §5; sandboxing is in the "build first" tier of every production write-up. | `[sandbox] mode = "workspace"`: shell commands run under bubblewrap (Linux) or a Seatbelt profile (macOS) — workspace + temp writable, the rest read-only, network off unless enabled. Fail-closed: requested-but-unavailable means the command does not run. |
| 4 | **Declared file scope reported, not enforced.** The surgical partition told you *after* a build that the agent wrote outside its declared ownership; nothing stopped the write. | §1/§8: a sensor without a control repeats the mistake; the taxonomy's core point is that enforced rules beat suggestions. | Tool-layer scope enforcement: when ownership is declared (`oah run --scope`, orchestrate contract ownership), `write`/`edit` outside it are refused as tool errors, with traversal-resistant path normalization. The post-hoc partition remains as the sensor. |
| 5 | **No plan mode outside orchestrate.** The plan *phase* existed inside `oah orchestrate`, but a plain run or chat turn could not be made read-only-plan-first. | §4; a standard permission mode in the leading tools. | `oah run --plan` and chat `/plan`: read-only tool set by definition allowlist *and* registry denial (two layers, mirroring phase policy), a plan-shaped system prompt, and an explicit "no files were changed" close. |

## Deliberately skipped, and why

- **Session fork / tree sessions.** Rewind + resume cover the
  recovery use case; a branching session format is a storage-format
  change whose migration cost is out of proportion to the added
  value today. Revisit if users actually branch explorations.
- **MCP OAuth.** Each server provider's consent flow differs, needs
  an interactive browser round-trip, and cannot be verified end to
  end in this environment. Token-based servers already work via
  `bearer_env`. Revisit with a concrete server that requires it.
- **Daemon / scheduled runs.** Scheduling belongs to the OS
  scheduler; `oah loop` plus hooks cover the in-harness part.
  A daemon would add a service-management surface (lifecycle,
  logging, upgrade) that is not harness quality.
- **Cache keepalive pings.** Deliberately gaming provider cache
  residency is an externality the caching literature itself flags;
  oah uses breakpoints honestly and takes the TTL it is given.
- **Editor/IDE integration.** Valuable, but a separate product
  surface (protocol server + per-editor work), not a harness-core
  milestone. The CLI remains the interface; MCP serve already lets
  other tools drive the harness's tools.
- **Orchestrate lesson capture** was on the candidate list from an
  older note; verification against the current code shows both the
  swarm and single build paths already capture lessons, outcomes,
  and artifacts. Not a gap.
