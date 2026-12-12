# Lean runs — a smaller surface for strong models

oah's standard surface assembles a system prompt per run (skills
listing, project instructions, established lessons, a governing
spec) and offers every tool the setup registered — the seven
built-ins plus the `skill`, `remember` and `diagram` tools, the
code-index tools, subagent/team tools and whatever MCP servers
brought. That assembly earns its keep with most models.

A frontier model often does better with less decided for it.
Four features shrink the surface — independently, and
composably. The prompt profile is tier-aware by default
(`auto`): a frontier-tier model gets the lean surface below,
every other tier — and any model the catalogue cannot tier —
keeps the standard assembled surface, because scaffolding that
is overhead for a frontier model is what makes a weaker one
reliable, and unknown is not evidence of strength. Explicit
`standard`/`lean` settings and the `--standard`/`--lean` flags
always win. Bash-only and the scratchpad stay opt-in; under
`auto`, a frontier model also gets model-managed context
unless `[context] self_manage = false` says otherwise. The
code lives in
`src/lean.rs` (profile + prompt), `src/scratchpad.rs` (the
scratchpad), `src/selfcontext.rs` (model-managed context) and
the wiring in `src/agent.rs` / `src/main.rs`.

## The lean prompt profile

```toml
[prompt]
profile = "auto"     # default; "lean"/"standard" force it,
                     # or: oah run --lean / --standard "…"
```

The assembled prompt is replaced by one short descriptive
prompt (210 words, pinned by a test so it cannot quietly grow
back into a rulebook). It says what the runtime is — one loop,
tools executed, results appended — and what ends a task, and
nothing about how to work: no workflow, no prescribed steps.

What still rides along, because it is the user's own instruction
for the run rather than harness scaffolding:

- a governing spec (`--spec` / the spec gate), verbatim;
- the scratchpad section, when the scratchpad is on;
- the plan-mode note, when plan mode is on.

What does not: the skills listing, project instructions
(AGENTS.md and friends) and the lessons section. A lean run that
needs them reads the files itself — that is the point of the
profile. An unknown profile value in `oah.toml` is a startup
error, never a silent standard run.

## Bash-only mode

```toml
[tools]
mode = "bash-only"   # or: oah run --bash-only "…"
```

The model is offered the `bash` tool and nothing else, and does
everything else — reading, writing, searching, editing — through
the shell. Enforcement is layered, like plan mode's:

1. setup registers no external tools and spawns no MCP servers
   (their tools could never be offered, so starting them would
   be waste);
2. the definition allowlist is exactly `["bash"]`, so no other
   tool is even described to the model;
3. the loop itself refuses a call to anything else — a model can
   hallucinate a call it was never offered — and tells it to use
   the shell instead.

What does NOT shrink: the protections. The human-only approval
gate still reviews shell commands, the OS sandbox still applies
(`[sandbox]` / `--sandbox`), budgets and step caps still bind,
and hooks still fire. Bash-only is a smaller *surface*, not a
weaker *boundary* — the shell was always the most powerful tool
in the registry, and it keeps every check it had.

Composed with the lean profile (`--lean --bash-only`), a request
carries ~450 estimated tokens of fixed overhead (the 210-word
prompt plus the one tool definition), against ~990 for the
standard surface measured on this repo's own setup — and the
standard side keeps growing with every skill, instruction file
and MCP tool a setup adds, while the lean side is constant.
(Measured with the repo's chars/4 estimator in
`tests/lean.rs::lean_surface_measures_far_below_standard`.)

## The session scratchpad

```toml
[context]
scratchpad = true    # or: oah run --scratchpad "…"
```

A working-context file the model keeps for itself. When enabled,
the harness derives one file from the session file's path —
`<session>.context.md`, beside the session JSONL — and:

- includes its current contents in the system prompt at **every
  step** (the prompt is reassembled per step, so an edit lands
  in the very next request), under a short header naming the
  file and the deal: keep it short and true, it is re-sent every
  step;
- offers a `scratchpad` tool (`read` / `write`, write replaces
  the whole file) to maintain it.

The file is plain Markdown, so the model can equally edit it
with `write`/`edit` — or, in bash-only mode where the scratchpad
tool is not offered, with shell redirection. What stays in the
model's working context becomes the model's own editorial
decision instead of a harness threshold. (Automatic compaction
of the conversation still exists and is unchanged; the
scratchpad is the part curated by hand, and the two compose: a
good pad survives a compaction intact.)

Bounds and edges:

- The prompt section caps the pad at 4,000 characters and says
  so when it truncates — an over-long pad is the model's cue to
  prune it; the file itself is never cut.
- An absent or empty pad adds nothing to the prompt.
- Persistence is the file itself: resuming the session
  (`--resume`, `oah sessions resume`, the next chat turn)
  reattaches to the same file, so the notes are found exactly as
  they were left.
- Subagents and team members do not get the pad — it belongs to
  the top-level session. A parent that wants a child to know
  something puts it in the child's task text.

## Model-managed context

```toml
[context]
self_manage = true    # or: oah run --self-manage "…"
```

Threshold compaction decides for the model: when the context
crosses a fixed fraction of the cap, older messages are replaced
by a summary whether or not they were still useful, and until
that moment stale output rides along at full price. A strong
model can do better when it can see the meter and choose what
goes. With `self_manage` on, the loop:

- appends a one-line **meter** to the system prompt at every
  step — estimated context tokens against the cap (with the
  percentage), the step number, cost so far (or "cost unknown"
  for an unpriced model — never $0), and how many tool-result
  entries are prunable right now and how many chars they hold.
  The meter is runtime data appended after the prompt, lean or
  standard; neither prompt's text changes.
- offers a **`prune_context`** tool. `list` enumerates the
  prunable entries (message index, kind, chars, short preview);
  `drop` takes indices plus an optional note and replaces those
  tool-result contents in place with a short marker —
  `[pruned by model: <note>]` — preserving the tool-result
  structure, ids and error flags, and reports how many entries
  were pruned, how many chars were freed, and the new estimated
  context size. Invalid, protected, duplicate and
  already-pruned indices are reported back, never silently
  ignored, and dropping twice is a no-op the second time.

Only tool-result contents are prunable — they are the bulk of a
long run's context and the part that goes stale (a superseded
file dump, an old test log). The first message and the most
recent messages (the same `keep_recent_messages` window
compaction keeps) are protected, so the task and the current
thread of work cannot be pruned away. The tool is pushed before
the allowlist filter like the scratchpad tool, so plan mode and
bash-only mode unoffer it and the loop refuses it there.
Subagents and team members do not inherit it — it belongs to
the top-level session. The trace records
`self_manage_context: true` so a graded run shows the shape the
model worked under.

It composes with the other features rather than replacing them.
The scratchpad is where facts worth keeping go before their
source output is pruned — note it, then drop it. Threshold
compaction stays exactly as configured and remains the
backstop: if the model never prunes, or prunes too late,
compaction still fires at the same threshold. Protections are
unchanged — gate, sandbox, write scopes and budgets bind
exactly as before; pruning only ever removes the model's own
stale tool output from its own context.

When to use it: frontier models on long runs, where context
fills with output whose value the model can judge better than a
threshold can. For weaker models, leave it off and keep
threshold compaction as the only mechanism — a model that
cannot judge what is stale will either never prune (no harm,
one meter line per step) or prune what it still needs (real
harm, and the output must be re-fetched).

## Choosing

The tier-aware default encodes that trade: the standard
surface spends tokens to make weaker models reliable; the lean
surface saves them and leans on the model's own judgement. If a
run's model keeps ignoring its tools' affordances, wandering
without the instructions, or flailing without structure, it is
telling you it wants the standard surface back.
