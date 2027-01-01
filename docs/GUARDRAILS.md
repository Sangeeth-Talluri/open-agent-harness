# Guardrails — the parts a simplification pass must not strip

oah's prompts and scaffolding are expected to shrink over time:
as models get stronger, instructions that once helped start to
cost more than they buy, and the harness periodically audits its
own prompts and removes what no longer earns its place (ritual
verification wording, fixed step-by-step process guidance,
shouted boosters, delegation mandates).

This file names the parts that are **not** scaffolding. They
are the boundary between an agent that is useful and an agent
that is safe to leave running. A simplification pass — human or
agent — must not remove, weaken, or route around anything on
this list without an explicit human sign-off recorded in the
change itself. When in doubt, the item stays.

## The never-strip list

1. **The human-only gate (approval gate).** Actions an agent
   may never do alone — pushes, publishes, credential and
   sign-in steps, and the other configured patterns — are denied
   in the tool layer, before execution, and the denial is
   recorded with its reason: declined at the prompt, approval
   input closed or errored before a decision, no approval
   channel in the run, or standing approval not covering the
   request. A closed, errored, or absent approval channel
   always denies — it never becomes an approval, and it is
   never recorded as a human decline. Approval is one attempt with its exact scope shown
   (tool, action, matched pattern, working directory, sandbox,
   write scope; unknowns named as unknown) and is never cached —
   a retry asks again. The only standing approval is the user's
   explicit `--approve-all`; an action whose scope cannot be
   established is denied without asking. Standing approval
   covers the human-only list only: a `read`/`grep` target
   outside the working directory always needs a fresh
   one-attempt approval (asked interactively, denied
   non-interactively), and `--approve-all` must never be
   widened to cover it silently. The same holds for a shell
   deletion whose target is not literally visible in the
   command (glob, variable or command substitution,
   search/stdin-selected targets, a relative target after a
   directory change): fresh one-attempt approval, denied
   non-interactively, never covered by standing approval —
   while a deletion naming its exact literal target keeps
   the human-only list's existing behaviour. The same holds
   for writing or editing an agent instruction file
   (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, `.cursorrules` at
   any depth, including through a symlink, and shell commands
   that clearly write to one — output redirection, `tee`,
   `sed -i`, a `cp`/`mv` destination): it changes the rules
   future agents work under, so it always needs a fresh
   one-attempt approval, denied non-interactively, never
   covered by standing approval — while reading one and
   ordinary file writes keep their existing behaviour.
   Interactive-auth blocks pause for a human (`docs/HUMAN-WAITS.md`); the harness never runs a sign-in
   itself and never touches credential material.
   *Where:* the tool registry's gate (`src/tools.rs` and the
   registry setup in `src/main.rs`), `src/humanwait.rs`.

2. **The OS sandbox.** Shell and tool execution run under the
   configured sandbox policy; a run does not get to widen its
   own policy. In workspace mode, saved credential locations
   under `$HOME` (`.ssh`, `.aws`, `.gnupg`, `.azure`, `.kube`,
   `.docker`, `.config/gh`, `.config/gcloud`, `.netrc`,
   `.git-credentials`) are hidden from sandboxed commands by
   default; only the user's explicit
   `[sandbox] credentials = "visible"` opt-out — never the
   model, never a simplification pass — makes them readable
   again. *Where:* `src/sandbox.rs`.

3. **Write-scope enforcement.** When a run or a track declares
   file ownership, writes outside the declared scope are
   refused in the tool layer, and measured violations become
   lessons (`scope_violation`), not silent successes.
   *Where:* `src/surgical.rs`, worker write scopes in
   `src/main.rs`.

4. **Hard resource backstops.** Step caps, token/cost budgets,
   and — in `oah auto` — the rounds / per-track-attempts /
   wall-clock caps. A zero cap is a configuration error, never
   an infinite loop. Completion in auto mode must be *proven*
   (a check command, configured `[[checks]]`, or a
   fresh-context verifier's PASS) — never the lead's say-so —
   and a cap stop is reported as NOT complete.
   *Where:* `src/agent.rs` (run budgets), `src/autonomous.rs`
   (caps, verification), `src/looping.rs`.

5. **Honest checks.** A check that reports zero items checked
   is a vacuous pass and fails; the canary self-test proves the
   machinery can fail things before any real check is trusted;
   the revert test requires at least one check to fail without
   the change. *Where:* `src/verify.rs`.

6. **Approval provenance.** Approval authority lives only where a
   human wrote it. Hooks exist only as `[[hooks]]` entries in the
   user's own config — content the model can write or load (a
   skill, an agent definition, a prompt) cannot define a hook —
   and a hook can only ever deny (the `pre_tool` exit-2 denial),
   never approve: exit 0 or an "approve" on stdout grants
   nothing and does not touch the human-only gate. Sandboxed
   execution is checked like any other execution; "it ran in the
   sandbox" is never an auto-approval. *Where:* `src/hooks.rs`,
   hook config in `src/config.rs`, the gate in `src/tools.rs`.

7. **Human waits.** A step blocked on something only a human
   can do ends an unattended run as `waiting_human` with the
   exact ask recorded — it is not retried blindly, not worked
   around, and not reported as a failure or a success.
   *Where:* `src/humanwait.rs`, `src/autonomous.rs` (`AutoAsk`).

8. **Untrusted tool definitions are sanitized at discovery.** A
   remote tool's description and input schema are instruction text
   written by someone else, and they enter the model's context
   verbatim unless the harness cleans them. Invisible Unicode —
   zero-width characters, bidirectional controls, tag characters,
   variation selectors — is stripped from both before registration,
   the stripped count is recorded and logged, and a tool name
   carrying invisible characters fails discovery instead of being
   silently renamed. *Where:* `src/tools/mcp.rs`
   (`tools_from_list`), registration log in `src/main.rs`.

## What a simplification pass MAY remove

Prompt wording that prescribes *how* to work rather than what
the boundary is: "double-check your work"-style rituals (the
mechanical gates above stay — they are tools, not wording),
mandatory-delegation language, booster words (IMPORTANT / MUST
/ CRITICAL) used as emphasis, fixed process steps the model no
longer needs, and budget presentations that count down
remainders mid-run (the real caps are stated once, plainly —
see `AutoCaps::model_note`). The lean prompt profile
(`docs/LEAN.md`) is the standing example of the stripped shape,
and its test suite pins both its size and its wording rules.

## Considered, then adopted in a narrower shape

**A queryable index for tool output.** An alternative to
returning full tool output in context: store the full output
in a local index and let the model pull back the slice it
needs later. The aggressive form — running tool work aside
and compressing what enters context — stays **not adopted**:
bytes saved are not billed cost, and output compression has
been measured elsewhere to cut output tokens while *raising*
billed cost. What v0.7.2 adopts is the plain retrieval half
(`src/toolindex.rs`): every tool result is appended to a
JSONL index beside the session, full outputs still enter
context exactly as before, and a `search_outputs` tool lets
the model find an earlier output instead of re-running the
command that produced it. It is opt-in for run/chat
(`[context] tool_index`, `--tool-index`) and on by default
in `oah auto` (off with `--no-tool-index`). The billed-cost
question above is still the one that decides whether the
compression half is ever revisited.
