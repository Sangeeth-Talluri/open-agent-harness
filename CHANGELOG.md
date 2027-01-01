# Changelog

## 0.7.37 — 2027-01-01

An agent instruction file is not ordinary project content:
it is loaded into every future run in that tree, so writing
one changes the rules future agents work under — including
agents that never saw this run. That rule change now needs a
fresh human approval, and standing approval never covers it.

- **Instruction-file writes ask fresh** (`src/tools.rs`): a
  `write`/`edit` whose target is `CLAUDE.md`, `AGENTS.md`,
  `GEMINI.md`, or `.cursorrules` — at any depth, so
  `pkg/CLAUDE.md` and `.claude/CLAUDE.md` count, and through
  a symlink that resolves to one — is a boundary rule like
  the outside-workspace read and the non-literal deletion:
  a fresh one-attempt approval request with
  `standing_approval_allowed: false`, asked interactively,
  denied when nobody can be asked, and the denial recorded
  with its reason. The blocked result names the file and
  says plainly that writing it changes the rules future
  agents in the tree work under. `--approve-all` was given
  for the human-only list, without seeing these new rules,
  so it does not cover them.
- **Clear shell writes are the same boundary**: an output
  redirection onto an instruction file (`>`, `>>`, `&>`,
  `2>`, …), `tee` naming it, `sed -i`/`--in-place` editing
  it, or a `cp`/`mv` destination landing on it (the
  destination itself, a `-t` target directory, or a
  destination directory joined with the source's instruction
  name) — including through `sudo`/`env`/`timeout` wrappers,
  nested `sh -c`/`eval`, and command substitution, judged by
  the same shell tokenizer as the deletion boundary. It is a
  text analysis, not a shell: a write hidden in another
  language's code, behind a variable target, an alias, or a
  script file is not seen here.
- **Unchanged**: reading an instruction file (`cat`/`grep`/
  `head`, the `read`/`grep` tools, copying away from it,
  mentioning its name in a quoted string) and ordinary file
  writes never prompt and keep their existing behaviour, as
  do the human-only list, write scope, checkpoints, and
  every guardrail. The `bash`/`write`/`edit` tool
  descriptions, README, and `docs/GUARDRAILS.md` state the
  boundary where a reader looks for it.
- 674 tests (1 ignored).

## 0.7.36 — 2026-12-31

A broken hook fails the same way on every event, and the
run's warnings used to say so every time — the same advisory
printed once per tool call, burying the warnings that were
new. Identical hook advisories now show once per run, with
the repeats counted and reported, never silently dropped.

- **Advisories deduped by exact text, counted**
  (`src/hooks.rs`): `HookRunner` keeps interior tallies keyed
  by the warning text (it is shared through an `Arc` by a
  run's subagents and team members, so the count covers the
  whole run). The first occurrence surfaces exactly as
  before; repeats are suppressed from `HookOutcome.warnings`
  and tallied in first-seen order.
- **The count is surfaced before the run finishes**
  (`src/agent.rs`, `src/main.rs`): a top-level run resets the
  tallies at its start and appends one summary line per
  repeated advisory to its final warnings ("hook advisory
  repeated N times in total: …"). Taking a summary advances
  a reported watermark, so repeats arriving after it — a
  post-run `eval_finished` hook, a team member still
  running — are reported by the next summary or carried
  into the next run's warnings instead of being dropped or
  printed twice.
- **Unchanged**: deny behavior (a `pre_tool` exit-2 denial is
  a decision, never deduped), trace spans and captured hook
  output for every firing, and the first warning's text.
  Guardrails untouched.
- 671 tests (1 ignored).

## 0.7.35 — 2026-12-30

Approval channels fail closed, and a denial says why. The
gate already denied when its input closed or errored, but the
recorded denial was one generic "no" — an audit could not tell
"the human declined" from "the channel went away" or "nobody
could be asked at all".

- **Denials carry their reason** (`src/tools.rs`):
  `Approval::Deny` now carries a `DenialReason` — declined at
  the prompt, approval input closed (EOF) before a decision,
  approval input errored before a decision, no approval
  channel in a non-interactive run, or standing approval
  (`--approve-all`) not covering the request. Every blocked
  result records it verbatim ("approval denied: …"): the
  human-only gate, the outside-workspace read boundary, the
  non-literal deletion boundary, and the loop-tool gate in
  `src/agent.rs` all thread the same reason through.
- **Prompt input mapped honestly** (`src/main.rs`): the line
  prompt's contract is now a pure, tested mapping — only an
  explicit y/yes allows, any other line (bare Enter included)
  is a decline, EOF is a closed channel, and a read error is
  an errored channel. The raw-mode keypress path likewise
  records end-of-input as a closed channel instead of a
  decline. The terminal confirmation prints the reason too.
- **Unchanged**: who is asked, what standing approval covers,
  and the one-attempt rule are untouched; no approval path
  widened. Guardrails strengthened, none weakened
  (`docs/GUARDRAILS.md` item 1 now names the recorded reason).
- 665 tests (1 ignored).

## 0.7.34 — 2026-12-29

Pattern matching is boundary code. A glob pattern comes from
the model, and the matcher behind `glob` and `grep`'s file
filter was naive recursion: every `*` re-tried every split, so
`*a*a*a*…b` against a long run of `a`s took time exponential
in the number of stars, and a long pattern recursed as deep
as it was long. One crafted pattern could hang a file listing.

- **Bounded glob matching** (`src/tools.rs`): patterns are
  capped at 1,024 bytes and paths matched against them at
  4,096 bytes (`MAX_GLOB_PATTERN_BYTES` /
  `MAX_GLOB_PATH_BYTES`); past either, matching fails closed.
  The matcher itself is now iterative — each (pattern position,
  path position) pair decided once, from the end backwards, in
  a four-row ring — so its work is proportional to
  pattern × path with no recursion depth to exhaust. What
  matches is unchanged (`*` inside one segment, `**` across
  `/`, `**/` collapses, `?` one byte), pinned by an exhaustive
  small-case equivalence test against the old semantics.
- **Refused by name, never silently empty**: the `glob` tool
  and `grep`'s glob filter reject an over-limit pattern before
  scanning, naming its size and the limit — counts only, the
  pattern itself is never echoed — instead of reporting a
  clean "no files matched" / "no matches" for a pattern that
  was never really tried. Both tool descriptions state the
  limit.
- **Write-scope entries bounded the same way**
  (`src/surgical.rs`): a declared ownership entry past the
  pattern limit, or a path past the path limit, matches
  nothing — out of scope, failing closed — instead of making
  the scope check scan without bound.
- **Unchanged**: the approval gate, sandbox, and write-scope
  rules are untouched; this bounds the matcher those checks
  and tools rely on. Guardrails strengthened, none weakened.
- 663 tests (1 ignored).

## 0.7.33 — 2026-12-28

A decision waiting on a human must stay visible. A session
paused on a human action used to look, in `oah sessions`,
exactly like a finished one — the pending decision was only
discoverable by resuming it or reading the transcript.

- **Pending decisions in the sessions list**
  (`src/session.rs`, `src/main.rs`): each listed session now
  carries its unresolved human waits as a count and kind
  (`1 pending (human_wait:bash)`), shown in the rich table's
  new `pending` column and as a `[…]` marker on plain lines,
  with a closing line counting how many sessions are waiting
  on a human decision. The marker stays until the decision
  is answered; a resolved wait stops showing. Only count and
  kind are ever shown — never the blocked command, its
  instructions, or any other wait content, and a tool name
  that is not a plain identifier is dropped rather than
  echoed from the file. A wait recorded before a corrupt
  line in the file is still reported.
- **Same rule as resume**: the list applies the exact rule
  resume already used — the latest wait with no resolution
  after it is pending, and a re-presented wait (the retry
  hit the same wall) is still one decision, not two — so
  the list and the resume can never disagree about whether
  a session is waiting.
- **Unchanged**: the approval gate, sandbox, and write-scope
  are untouched; this only makes an already-recorded wait
  visible in listings. Settled sessions list exactly as
  before.

## 0.7.32 — 2026-12-27

A deletion is only as reviewable as its target. `rm -rf build`
names exactly what goes; `rm -rf *` does not — and standing
approval given earlier cannot have seen what a glob, variable,
or search will select at run time.

- **Non-literal deletion boundary** (`src/tools.rs`): a shell
  deletion whose target is not literally visible in the
  command now needs a fresh one-attempt approval, exactly like
  an outside-workspace read — asked interactively, denied when
  nobody can be asked, and never covered by the standing
  `--approve-all` opt-in. Covered shapes: glob targets
  (`rm -rf *`, `rm *.log`), variable and command substitution
  (`rm -rf "$DIR"`, `rm -rf $(cat list)`), the home directory
  itself (`rm -rf ~`), a relative target after a directory
  change (`cd build && rm -rf out`), targets selected by a
  search (`find . -name '*.tmp' -delete`, `-exec rm {} +`) or
  supplied on stdin (`ls | xargs rm`), a whole-tree
  `git clean` with no pathspec, and the same shapes nested in
  `sh -c`, `eval`, command/process substitution, and behind
  wrappers (`sudo`, `env`, `timeout`, ...). The denial names
  the reason and the way out: name the exact target(s)
  literally, or have the human approve that exact command.
- **Literal targets unchanged**: `rm -rf build` keeps its
  existing behaviour (human-only list, standing approval
  covers it unasked), as do quoted literals (`rm -rf '*'`),
  mentions (`echo rm -rf *`), comments, heredoc bodies, and
  `argv` words, which run without a shell and are literal by
  construction. One fresh decision covers a call that is both
  non-literal and human-only; it is never asked about twice,
  and a retry asks again.
- **Honest limits**: this is a text analysis of the command,
  not a shell. Deletion hidden in another language's code, an
  alias or function body defined elsewhere, or a script file
  is not seen here — the human-only list remains the bound
  for those — and an unusual shape that still names a
  deletion command with an expansion in it asks rather than
  runs. Guardrails strengthened, none weakened
  (`docs/GUARDRAILS.md` item 1 now names this boundary).
- 657 tests (1 ignored).

## 0.7.31 — 2026-12-26

The loop now stops when it is going in circles successfully.
The same-failure breaker only saw failures; a model re-reading
the same file, re-running the same passing command, or polling
something that never changes burned turns until the step cap.

- **Degenerate-output breaker** (`src/agent.rs`): consecutive
  identical tool calls returning identical output — same tool
  name, same input (canonical JSON, so key order does not
  matter), same output and error flag, success or failure —
  trip a deterministic breaker at the limit instead of
  forwarding more turns into the same circle. The run stops as
  a circuit breaker (never completed), with a
  `degenerate_output_breaker` lifecycle event, a warning, and a
  stop reason carrying counts, the tool name, and a signature
  hash prefix only — only the signature's SHA-256 is kept, and
  input/output content is never stored or echoed in the event
  or stop reason. The first breaker to trip in a step owns the
  stop reason; the step's remaining calls still execute and are
  recorded, exactly as with the same-failure breaker.
- **Configuration**: `max_same_output` on `AgentConfig` and in
  `oah.toml`, default 3; 0 disables the breaker, restoring the
  pre-breaker behaviour exactly. Subagents and team members
  inherit it with the rest of the config.
- **Honest limits**: identical output is a proxy for no
  progress, not proof of it. Only consecutive repeats count —
  a different call, or the same call returning changed output
  (polling a value that is actually moving), resets the count,
  and different inputs returning the same output never
  accumulate. A deliberate wait loop polling a value that
  stays put for the whole limit will trip it; raise the limit
  or set 0 for such runs. The same-failure and
  consecutive-error breakers behave exactly as before.
  Guardrails untouched.
- 655 tests (1 ignored).

## 0.7.30 — 2026-12-25

Compaction accounting now counts the incoming prompt. A large
new prompt on top of a long conversation used to go out
uncounted — the only compaction check read the provider's
usage after a step was already sent — so the turn could
overflow and need recovery instead of compacting first.

- **Preventive compaction before the step** (`src/agent.rs`):
  when a prompt just arrived for a turn or step (the trailing
  user message at run start, plus any team inbox messages
  drained at a step boundary), its estimated size is counted
  alongside the existing conversation before the model call.
  When the counted total crosses the same cap × threshold rule,
  compaction runs first, through the exact same path as the
  post-step check — checkpoint, `pre_compaction` event,
  extractive or model-written summary with recorded fallback,
  governor bookkeeping (the execution was extracted into one
  shared helper so the two checks cannot drift). The incoming
  prompt itself is never summarized away: the recent tail keeps
  at least the incoming messages, even when `keep_recent` is
  configured smaller.
- **Accounting recorded, counts only**: every compaction now
  carries its accounting — existing tokens, incoming prompt
  tokens, whether an incoming prompt was counted, total, cap,
  threshold, preventive or post-step — in the `pre_compaction`
  event payload and the compaction span meta. Never prompt
  content.
- **Honest limits**: the incoming size is the same chars/4
  estimate used elsewhere, not a provider count, so a prompt
  near the boundary can still land on the wrong side of it; the
  post-step check remains as the backstop. No incoming prompt,
  or a small one that keeps the total under the threshold,
  changes nothing — behaviour is exactly as before, including
  the guard that a conversation too short to summarize is left
  alone (a single huge first prompt still cannot be compacted
  away; it is the task). Guardrails untouched.
- 648 tests (1 ignored).

## 0.7.29 — 2026-12-24

A successful provider response no longer vouches for its own
tool calls. If the response stopped for a reason the harness
does not recognize, or hit the output-token limit, any tool
calls it carries are now refused — none of them execute.

- **Stop-reason gate before tool execution** (`src/agent.rs`):
  the loop checks the stop reason before budgets and before any
  tool runs. An unrecognized stop reason or the token limit,
  combined with tool blocks, refuses every call in that
  response: the input may be partial, or may have failed a
  provider-side check the harness cannot see, and executing it
  would act on input nobody validated. The run stops with the
  new `provider_stop` stop (trace status `failed`, never
  `completed`), a warning and a `tool_calls_refused` lifecycle
  event name the stop reason, the refused count, and the tool
  names — never tool input contents. The provider-supplied
  reason string is stripped of control/invisible characters
  and capped before it is recorded. Usage and cost for the
  refused response stay counted: a billed refusal is a real
  cost line, and the warning says what it cost when the price
  is known.
- **Unknown stop reasons survive parsing**: two streaming
  paths folded an unrecognized stop/finish reason into a clean
  finish, which would have hidden exactly the responses the
  gate exists for. Streamed and non-streamed parsing now share
  one mapping per wire format, and an incomplete response
  carrying a tool call is reported as hitting the token limit
  rather than as a clean tool-use finish.
- **Honest limits**: a normal finish carrying complete tool
  blocks still executes — some providers report that shape, so
  refusing it would break working providers. The gate fires
  only when tool calls are present; a text-only response under
  an unrecognized or token-limit stop ends as it did before.
  Refused tool blocks remain in the recorded conversation with
  no synthetic tool results, the same shape a budget stop
  leaves. Guardrails untouched.
- 644 tests (1 ignored).

## 0.7.28 — 2026-12-23

Memory now has a consolidation view: `oah memory consolidate`
reports the store's two tiers and what periodic tidying would
look at — without touching a single record.

- **Hot vs cold tiers** (`src/memory.rs`,
  `consolidation_report_at`): active records recall serves are
  the hot tier; superseded records kept as history are the cold
  archive. The report counts both.
- **Pending work, three kinds**: raw captures still tagged
  `inbox` (awaiting promotion into a typed record or retirement
  by superseding), active records whose summaries duplicate each
  other once case, punctuation, and whitespace are normalized
  away (normalized-exact only — fuzzy near-duplicate judgement is
  left to a human, so two different claims are never guessed to
  be one), and active episodic records older than `--stale-days`
  (default 90), candidates to distill or retire. Superseded
  records are already cold and never count as pending; typed
  records are standing knowledge and never count as stale.
- **Advisory only, fast-exit**: the report never edits, archives,
  or deletes — acting on it means appending a record that
  supersedes, per the write-history discipline. `--dry-run` is
  accepted for schedulers (the report is always a dry run),
  `--json` emits the serializable `ConsolidationReport`, and
  when nothing is pending the command says so plainly so a
  periodic job can exit fast. Guardrails untouched.
- 637 tests.

## 0.7.27 — 2026-12-23

A remote tool definition is untrusted instruction text: its
description and input schema enter the model's context exactly as
the server wrote them. Invisible Unicode in either — zero-width
characters, bidirectional controls that reorder what a human
reviewer sees, tag characters that spell a hidden message one
invisible code point at a time — is now stripped at discovery,
before the tool is registered and before the model can see it.

- **Sanitized at discovery** (`src/tools/mcp.rs`,
  `tools_from_list`, split out of `discover` so the boundary is
  testable without a live server): every string in the description
  and the input schema — object keys and values, array items,
  nested either way — loses soft hyphens, Arabic letter marks,
  zero-width space/non-joiner/joiner and directional marks,
  bidirectional embeddings, overrides and isolates, word joiner
  and invisible operators, byte-order marks, variation selectors,
  and tag characters. Visible text in any script is untouched. If
  stripping makes two schema keys collide, the first in document
  order wins, deterministically.
- **Counts recorded, not silent**: each discovered tool carries
  `stripped_invisible_chars`, and registration logs the per-server
  total when it is above zero, so a server shipping hidden
  characters in its definitions is visible in the run log instead
  of quietly cleaned.
- **Names fail closed**: a tool *name* containing invisible
  characters fails discovery for that server (zero tools
  registered, error naming the server), because the name is the
  identity the server is called by — stripping it would either
  break the call or let two tools collide under one visible name.
  This is a new never-strip guardrail (`docs/GUARDRAILS.md` #8);
  the approval gate, sandbox, and write scope are untouched.
- **Honest limits**: only definitions are sanitized — tool
  *results* keep their existing treatment (secret redaction, size
  caps), and visible-but-deceptive text (a description that simply
  lies in plain words) is out of scope for a character filter.
  Stripping joiners can make a legitimate description render
  plainer (some scripts, emoji sequences); that trade is accepted
  and named. Homoglyph look-alikes in names are not detected.
- 635 tests.

## 0.7.26 — 2026-12-22

Reads outside the workspace are a boundary of their own:
`read` and `grep` aimed outside the working directory now
need a fresh human approval for that one attempt, and the
standing `--approve-all` opt-in does not cover them.
Standing approval was given for the human-only list, not as
a blanket licence to read anywhere on disk.

- **Fresh-approval requests** (`src/tools.rs`):
  `ApprovalRequest` gains `standing_approval_allowed`.
  Ordinary human-only actions keep `true`; an
  outside-workspace read carries `false`, its exact target
  (for `grep`, the pattern and the root), and a scope line
  saying standing approval does not cover it. `AllowGate`
  denies such requests instead of silently covering them;
  the new `StandingGate` delegates them to a fresh
  per-attempt gate, so `--approve-all` in an interactive
  front end still prompts for outside reads while the
  human-only list runs unasked, and `--approve-all` with
  nobody to ask denies them — the same fail-closed shape as
  the non-interactive `DenyGate` default. Approval stays
  one attempt, never cached: a retry asks again.
- **The boundary check** (registry `execute`, before the
  human-only list, so one decision covers the call):
  the `read`/`grep` target is resolved against the working
  directory and judged by lexical containment after
  normalization (`../` traversal cannot pose as inside),
  then by canonical containment when both paths exist, so a
  symlink inside the workspace pointing out counts as
  outside. It fails closed: a path spelled through a
  different alias of the same tree asks even though it lands
  inside. Inside-workspace reads are unchanged and never
  reach the gate. The denial names the target and the
  working directory and leaks no file content.
- **Honest limits**: only the named `read`/`grep` target is
  judged. Symlinks nested inside an in-workspace `grep`
  tree, and `bash`/`glob`/`ls`/`write`/`edit`, keep their
  existing bounds (sandbox, write scope, human-only list) —
  this slice does not claim to fence them. A legitimate
  outside read in a non-interactive run is now denied until
  a human approves that exact read interactively; that
  friction is the point of the boundary.
- 630 tests.

## 0.7.25 — 2026-12-21

File intake is bounded before it is anything else: `read` and
`grep` no longer load a whole file into memory to look at part
of it, so a hostile file — one huge line with no newline, an
endless stream, a giant tree — cannot make the harness
allocate or scan without limit. Incomplete coverage is marked
as incomplete, never reported as absence.

- **Bounded linear scan** (`src/tools.rs`,
  `scan_bounded_lines`): the one intake path both tools now
  share. It reads in fixed 8 KiB chunks under an 8 MiB
  per-file budget, keeps only the first 4 KiB of any line,
  and counts-and-discards the rest of a long line as it
  streams past, so memory stays bounded by the chunk plus one
  kept prefix however the input is shaped. A line that ends
  inside the budget reports its true size; a line cut off by
  the budget is reported incomplete with a lower-bound size.
  End of file and budget stop are kept apart throughout, so
  no caller can mistake "not looked" for "not there".
  Normal files keep exact `str::lines` semantics (CRLF
  endings, final line without a newline, no phantom line
  after a trailing newline).
- **`read`**: returns the requested range from the bounded
  scan, at most 2,000 lines whatever `limit` asks for (the
  cap is noted when it bites). A truncated line carries a
  marker naming how much was kept of how much; a scan that
  stops at the budget says the file continues; an offset the
  budget never reached is an error that says so plainly
  instead of claiming end of file. Binary content (a NUL
  byte) in the requested range is refused as text rather
  than forwarded lossily.
- **`grep`**: matches run on each line's kept prefix, under
  the per-file budget plus whole-search caps (10,000 files,
  64 MiB scanned). A binary file still contributes nothing,
  including hits found before its first NUL. When coverage
  was incomplete — a file hit the budget, lines were matched
  on a prefix only, or the search stopped with files
  unscanned — the result carries a `[scan incomplete: …]`
  note naming which, so "no matches" never claims more than
  was actually searched. The approval gate, sandbox, and
  write scope are untouched; this only bounds what the
  read-only tools ingest.
- **Honest limits**: a match hiding past a line's kept 4 KiB
  prefix, or past a file's 8 MiB budget, is missed — the
  incomplete-scan note is the mitigation, not a guarantee of
  coverage. Kept text is decoded lossily, so invalid UTF-8
  inside the kept prefix shows as replacement characters
  instead of failing the whole read as before. `edit` still
  loads its target whole, because it writes the file back;
  bounding that path needs a different design and is not
  claimed here. The standing test case is a long line with
  no newline, at both the scanner and the tool level.
- 627 tests.

## 0.7.24 — 2026-12-20

Compaction governor: a run now stops when compaction stops
producing novelty, instead of looping — compaction discards
what the next step needs, the model re-reads it, the context
passes the cap again, compaction discards it again, and tokens
keep forwarding without progress.

- **The governor** (`src/agent.rs`, `CompactionGovernor`): a
  pure counter over the run. Every tool call is recorded as it
  executes, signed by tool name plus its input as canonical
  JSON (object keys sorted recursively, so key order cannot
  disguise a repeat). A novel signature — a tool + input
  combination never seen in this run — is the progress signal
  and resets the counter; a repeat call, the re-read of what
  compaction discarded, does not. Each compaction that drops
  messages increments the counter, and at the limit the run
  stops as a circuit breaker: "compaction loop: N compactions
  with no novel tool call since last progress — context keeps
  discarding what the next step needs". The trip is a warning
  and a notice as well as the stop reason, and every compaction
  span now carries `compactions_since_progress` and `limit` in
  its meta, tripped or not, so a graded trace shows the counter
  climbing.
- **Configuration**: `max_compactions_without_progress` on
  `AgentConfig`, default 3, settable as `[compaction]
  max_without_progress` in `oah.toml`. 0 disables the governor
  entirely — nothing tracked, never trips, exactly the
  pre-governor behaviour. Subagents inherit the limit through
  the cloned config and each run governs itself. This only
  adds a stop: the approval gate, sandbox, write scope, and
  budgets are untouched.
- **Honest limits**: signature novelty is a proxy for progress,
  not progress itself. A novel-but-useless call resets the
  counter, and a genuinely productive repeat (re-running a
  test after an edit elsewhere) does not. The limit is small
  and the stop is reported with its reason, so a false trip
  costs a restart with a clearer picture, not silent work.
- 623 tests.

## 0.7.23 — 2026-12-19

Long tool output keeps its ending, and shell commands run
non-interactively by default: no more head-only truncation
throwing away the error at the end of a long log, and no more
credential prompt, editor, or pager hanging on a pipe until the
timeout.

- **Truncation from the middle** (`src/tools.rs`, `cap_result`,
  the one budget cap every tool result passes through): an
  over-budget result now keeps the first half of the budget and
  the last half, with one marker where the middle was naming
  how many of how many characters were omitted and what was
  kept. There is no full-output store behind the cap, so the
  marker says plainly that the omitted middle is not saved
  anywhere instead of pointing at a file that does not exist.
  Under-budget results are byte-identical to before, and cuts
  land on character boundaries. The cap still runs before the
  agent loop's secret redaction, so a secret kept in the head
  or tail is redacted exactly as before and the marker itself
  survives redaction untouched.
- **Non-interactive shell defaults** (`src/tools.rs`,
  `noninteractive_env_defaults`, applied by the `bash` tool and
  by lifecycle hooks in `src/hooks.rs`): stdin is closed
  outright, and the environment describes the pipe —
  `TERM=dumb` and `NO_COLOR=1` outright (a `TERM` inherited
  from the launching terminal would be a lie about the captured
  stream), plus `GIT_TERMINAL_PROMPT=0`, `GIT_EDITOR=false`,
  `GIT_SEQUENCE_EDITOR=false`, `GIT_PAGER=cat`, and `PAGER=cat`
  defaulted only when the user has not set them, so a deliberate
  value in the environment wins. The defaults are set on the
  possibly sandbox-wrapped child and pass through the wrapper;
  the gate, sandbox, and write-scope behaviour are unchanged.
- **Per-call `env` overrides** on the `bash` tool: an object of
  string values to set (`null` removes a variable), applied
  after the defaults so an explicit override always wins, as
  does an assignment inside the command itself. A mistyped
  override (non-string value, bad name) is an error the caller
  sees, never silently ignored. The tool description stays
  short enough for the lean surface budget.
- 616 tests.

## 0.7.22 — 2026-12-18

Tool output is secret-redacted before the model, the session
file, and traces see it: a command that prints a credential no
longer forwards the raw value into the conversation, the
session record, the trace, the lifecycle events, or the
tool-output index.

- **Redaction at the one convergence point** (`src/agent.rs`):
  every tool path — registry tools, subagents, team/context,
  scratchpad, the output index, context pruning, and the loop's
  own denials — returns through a single `output` value in the
  agent loop, and that value is now redacted once, right after
  execution. Everything downstream (the `ToolResult` the model
  reads, the session message, the trace span and its error
  field, the `post_tool` event, the tool-output index record,
  and the circuit-breaker failure signature) receives the
  redacted text. Files on disk are untouched; only what the
  harness forwards changes. The human-only denial marker
  survives redaction, so structural denial recording and the
  circuit breakers behave exactly as before.
- **Wider shapes, same narrow standard** (`src/memory.rs`,
  `redact_secrets`, shared with memory writes, error messages,
  and summaries): besides the existing cloud access keys,
  private-key blocks, bearer tokens, and API-key prefixes, it
  now covers values assigned to secret-named keys in
  `KEY=value`, `KEY: value`, JSON `"key": "value"`, quoted,
  connection-string, and `--flag value` forms (the key name
  stays visible, only the value becomes `[redacted-secret]`),
  JWTs, passwords embedded in URLs (user and host stay
  visible), and `Authorization:` header values. The secret word
  must be the deciding component of the key name, so
  `token_count`, `password_policy`, and `secretary_name` are
  left alone, as are bare prose mentions, short values, and
  placeholders (`example`, `changeme`, `<redacted>`, `${VAR}`
  references).
- Default-on, no toggle: there is no config switch to turn
  this off, matching the existing memory-write redaction.
- Honest limits: this is shape matching, not understanding. A
  secret in an innocuously-named variable, split across lines,
  encoded, or shorter than eight characters in an assignment
  can still pass; a value the model itself writes into a tool
  *input* (a command it composed) is the model's own text and
  is not rewritten. Redaction protects the forwarding path —
  it does not make printing credentials safe.
- 610 tests.

## 0.7.21 — 2026-12-17

Crash-resume guard: a session that ended mid-turn no longer
resumes as if the last action simply had not happened.

- **Interrupted-tail detection** (`src/session.rs`,
  `interrupted_tail`, patterned on `pending_human_wait`):
  the last assistant tool call(s) with no matching recorded
  result — and nothing after them that moved the
  conversation on — are in flight; a truncated/corrupt
  final line (died mid-write) is reported as an unknown
  tail even when no call was recorded. Partial results
  report only the unanswered calls; rewinds are replayed,
  so a rewound-away call is not reported. A final assistant
  text, a final user message (died during the model call),
  and answered calls are clean tails, not interruptions.
- **Resume warns and tells the model** (`oah run`/`oah
  chat --resume`, `oah sessions resume`): the warning names
  each in-flight call (`bash: git push origin main` —
  input redacted and capped) and says it may have already
  run before the interruption. The model gets one labelled
  unknown-outcome tool result per call — which also keeps
  the replayed history well-formed — instructing it to
  verify the current state before repeating any
  side-effecting action, never posing as a real result;
  a truncated-only tail gets a plain note instead. An
  `interrupted_turn` session event records the finding, so
  the warning is never silent and the next resume does not
  warn again about the same call. A pending human wait
  still owns its resume first — that is the known paused
  state; this guard is for the unknown one.
- **`oah auto --resume`** warns and records the same event
  when no human ask is pending, since unfinished tracks
  re-run and a crashed action may repeat.
- Honest limits: the guard knows only what the session
  file recorded — it cannot tell whether an in-flight call
  ran, partly ran, or never started, and says so rather
  than guessing. Corrupt lines before the last are ignored
  exactly as message replay ignores them; only the final
  line reads as a crash truncation. In `oah auto` the
  warning reaches the human and the session file, not the
  fresh worker prompts. Verification before repeating is
  an instruction to the model, not a mechanical block.
- 607 tests.

## 0.7.20 — 2026-12-16

Approval is one attempt with its exact scope shown: the
human-only gate no longer asks about a bare action string, and
approving once approves nothing about a retry.

- **New `ApprovalRequest`** (`src/tools.rs`): the gate now
  receives the tool, the subject (what exactly would run), the
  human-only pattern that matched, the working directory, a
  sandbox description, and the declared write scope.
  `ApprovalGate::approve` takes the request; `DenyGate`,
  `AllowGate`, and the interactive prompt are updated, as are
  both call sites — the tool registry and the loop tools
  (team/context) in `src/agent.rs`.
- **The prompt shows the scope:** tool, action, matched
  pattern, working directory, sandbox, and write scope, ending
  with "approval covers this one attempt only — a retry asks
  again" and "Allow this one attempt? [y/N]". For shell
  commands the sandbox line states the consequences (mode,
  writable roots, network, credential visibility — including
  that sandbox-off means your permissions, unrestricted
  network, and visible saved credentials); for other tools it
  says plainly that the sandbox wraps shell commands only and
  does not bound this tool. The loop-tool call site states
  what it knows (tool, subject, pattern, session working
  directory, sandbox not applied) and marks the write scope
  unknown rather than inventing one. Undeclared scope ("none
  declared") and unknown scope are different facts and render
  differently.
- **Never cached, proven:** approval was already per-call;
  now a counting-gate test pins it — two identical human-only
  calls consult the gate twice, each request carrying tool,
  subject, pattern, cwd, sandbox, and write scope. The only
  standing approval remains the explicit `--approve-all`
  opt-in, now documented as such in `--help` and the README.
- **Fails closed on unstatable scope:** an empty tool name,
  subject, or pattern is denied without consulting the gate —
  there is nothing exact for a human to approve, and standing
  approval does not cover an unidentifiable action.
- Honest limits: the scope shown is the scope the harness
  controls. A shell command can still do anything its sandbox
  state allows (with the sandbox off, that is anything you
  can do), the write scope bounds `write`/`edit` only, and a
  remote tool's real effects remain whatever that server does
  with the arguments shown. Showing the scope makes the
  decision informed; it does not shrink what an approved
  attempt can do.
- 600 tests.

## 0.7.19 — 2026-12-15

Instruction files pinned by hash: `oah audit-files` gains a
lock/verify mode, so the always-loaded steering documents
can be checked offline against reviewed bytes.

- **`--write-lock`** records a SHA-256 of each discovered
  agent context file (`CLAUDE.md`, `AGENTS.md`,
  `.claude/CLAUDE.md`, `.cursorrules`, `GEMINI.md`) in
  `.oah/agent-files.lock` — one `<sha256>  <path>` line per
  file under a comment header, deterministic so regenerating
  an unchanged lock is a no-op diff. Commit the lock and
  regenerate it in the same change as any reviewed edit.
  An empty directory locks zero files, in the open, so a
  file added later shows up instead of passing unseen.
- **`--verify-lock`** recomputes the hashes fully offline —
  no network, no model — and reports each file as `ok`,
  `missing` (locked, not on disk), `differing` (hash
  changed, or present but unreadable), or `unverified`
  (present but never locked), with a plain summary line.
  Unlike the advisory audit, verify is a gate: missing or
  differing exits non-zero, so CI catches instruction bytes
  that changed without a reviewed lock update. Unverified
  is reported loudly but does not fail the gate alone —
  a new file is a review prompt, not proof a reviewed file
  changed.
- **Fails closed:** a missing or malformed lock is an error
  naming the fix, never a pass; lock entries naming a path
  outside the audited set, a bad hash, or a duplicate are
  rejected with the line named, never followed. Hashing is
  over raw bytes, so any change at all is a different file.
- Honest limit: a hash proves the bytes match what was
  locked; it says nothing about whether the locked text
  itself is safe or wise. The plain audit is unchanged —
  advisory, exit 0, edits nothing.
- 597 tests.

## 0.7.18 — 2026-12-14

Agent context files get a check-up: `oah audit-files`
audits the always-loaded steering documents for bloat and
leakage, deterministically and advisory-only.

- **New module `src/agentfiles.rs`:** shallow discovery of
  `CLAUDE.md`, `AGENTS.md`, `.claude/CLAUDE.md`,
  `.cursorrules`, and `GEMINI.md` in a directory
  (`oah audit-files [--cwd <dir>]`), each file checked for
  bloat past a lean ~200-line budget (with the approximate
  token cost of loading it every turn), formatting/lint
  rules restated in prose, generic clean-code advice the
  model already knows, duplicated lines within a file and
  verbatim across files, and very long procedural sections
  that read as inlined skill content. Fenced commands and
  "enforced by …" pointers are not flagged — boundaries and
  expensive commands are what these files are for.
- **Every finding names a destination:** linter/formatter
  config (plus hook/CI) for lint rules, an on-demand skill
  with a one-line pointer for procedures, a test, hook, or
  permission for rules that must always hold, and the
  archive before anything is deleted. The audit edits
  nothing, calls no model, and exits 0 like `oah skills
  lint`; a `--cwd` that is not a directory is the one hard
  error, so auditing nothing never reads as a clean bill.
- Honest limit: the leakage and generic-advice checks are
  named heuristics over specific phrasings, not a judgement
  of whether a rule is stale or wrong — that still takes a
  reader. Nested per-package context files are audited by
  pointing `--cwd` at the package.
- 590 tests.

## 0.7.17 — 2026-12-14

Invisible Unicode stripped from skill text at load: a
`SKILL.md` can carry characters a human reader cannot see
while a model still reads them, so they never reach the
listing or the loaded body.

- **Stripped at the choke point** (`parse_skill_md_full`,
  `src/skills.rs`): Unicode tag characters
  (U+E0000–U+E007F), bidirectional controls
  (U+202A–U+202E, U+2066–U+2069), zero-width characters
  (U+200B–U+200D) and the byte order mark (U+FEFF), and
  soft hyphens (U+00AD) are removed from the name,
  description, and body before any caller sees them.
  Visible text — non-ASCII scripts, emoji, ordinary
  whitespace — passes through unchanged. Stripping runs
  before the emptiness and name-shape checks, so a field
  made only of invisible characters is empty.
- **Counts recorded, warning surfaced:**
  `InvisibleStripCounts` (tag / bidi / zero-width /
  soft-hyphen) rides on `ParsedSkill` and `Skill`, all
  zero when the file was clean; discovery warns with the
  per-class counts when stripping occurred, in the same
  style as the oversized-frontmatter warning — the
  stripping is visible, never silent.
- Honest limit: this closes one vector only — invisible
  characters in skill files. Visible-but-deceptive text,
  homoglyphs, and other instruction-bearing surfaces
  (tool output, memory, fetched pages) are not covered
  by this change.
- 583 tests.

## 0.7.16 — 2026-12-13

Handoffs built from the transcript, never from agent notes:
`oah sessions handoff <n>` prints a deterministic brief —
no model call — assembled from what the session file recorded.

- **What it shows** (`render_handoff`, `src/session.rs`): the
  goal (first user message, verbatim), the latest user message
  when it differs, files touched (from tool-call inputs, capped
  at 50), tools used with counts, recorded failures (error tool
  results and typed request errors), stop reason, and any
  pending human wait with its instructions.
- **Claims stay labelled:** the last assistant message and any
  compaction summary are attached only as labelled claims, never
  as the handoff itself — the transcript is the source of truth.
- **Secrets redacted** with the same helper memory writes use,
  before anything is printed; long fields are capped.
- Honest limit: files touched means files named in tool inputs
  (`path`/`file_path`/`file`); a shell command that writes a
  file without naming it in those fields is not listed.
- 579 tests.

## 0.7.15 — 2026-12-12

Typed error classification for failed model requests: a
failed turn is recorded as an error with a typed reason,
never as a neutral completion.

- **`SessionEvent::RequestError`** (`src/session.rs`):
  provider, model, canonical model, a typed `error_type`,
  the message (secret-shaped text redacted with the same
  helper memory writes use, capped at 500 chars), and the
  request kind. Written by the agent loop on the executor,
  critic, and model-compaction request failure paths (the
  loop's three model-request paths) — every failed attempt,
  including ones routing retries or switches away from.
- **Classifier** (`classify_request_error`): deterministic
  string/status matching into a small stable set — `quota`,
  `rate_limit`, `auth`, `context_length`, `network`,
  `provider`, `tool`, `unknown`. Quota wording wins over a
  bare 429; a status code only counts when it appears as a
  status, not as a number inside an error body; anything
  unrecognised is honestly `unknown`, message kept. No new
  dependencies.
- **Aggregation**: `error_totals()` counts a session's
  failures by type; `oah sessions` shows the summary
  (e.g. `quota×2, auth×1`) when a session has any. Older
  sessions without error events read as zero recorded
  errors; message replay is unchanged.
- Honest limit: classification is only as good as the
  provider's error wording — a provider that says nothing
  useful lands in `unknown`, by design rather than by guess.

## 0.7.14 — 2026-12-11

Planner-context cost fix for `oah auto`, measured first: the
Dec 2026 dogfood spent most of its tokens planning — reads
re-sent every step, workers re-exploring what the planner had
already read.

- **Measured**: planner/replanner spend is counted separately
  in the auto state (`planner_tokens`, `planner_cost`), so the
  planning share of a run is a number, not an anecdote.
- **Planner digest**: the planner's findings prose (plan JSON
  stripped, capped at 6,000 chars) is stored in state and
  passed to every worker prompt with an explicit
  do-not-re-explore instruction; the planner prompt now asks
  for a findings section written for the workers.
- **Planner context controls**: plan-phase agents get the
  context meter + `prune_context` tool and compact at 50%
  instead of 80%, so exploration output is dropped once
  distilled instead of riding at full price.
- Honest limit: the saving is structural (workers start from
  the digest; planner context is prunable/compacted earlier)
  and now measurable per run — a live before/after token
  comparison still needs a quota-window dogfood run.

## 0.7.13 — 2026-12-11

Session usage events: a session file now records what each
model request cost, cached tokens included.

- **`SessionEvent::Usage`** (`src/session.rs`, written by the
  agent loop for executor and critic requests): provider,
  model, canonical model, full usage (input/output/cache-read/
  cache-write), cost (`None` = price unknown, never $0-as-free)
  and latency. Older sessions without usage events read as
  zero recorded usage; message replay is unchanged.
- **Aggregation**: `usage_totals()` sums a session with a
  cache-hit rate (`None` when no input was recorded);
  `oah sessions` shows tokens in/out and cache percentage per
  session.
- **Trace spans** carry `cache_read_tokens`/`cache_write_tokens`
  in request meta, so cache behaviour is visible in exports
  too, not only in the ledger.

## 0.7.12 — 2026-12-11

Hybrid local recall: memory search is no longer exact-token
only, and still needs no service, key or network.

- **Three signals, one score**: exact token overlap remains the
  base; TF-IDF cosine over the active store (stemmed terms,
  rare terms outweigh common ones) and a hashed
  character-trigram vector (morphology: "deployment" recalls
  "deploying") add bounded fuzzy evidence. A record with zero
  exact overlap can be recalled on strong fuzzy evidence alone,
  always below an exact match.
- **Honest scope**: this is lexical-vector similarity computed
  locally in-process — not semantic embedding search, and no
  cloud dependency was added. Failure boost, procedure ratings,
  scope partitioning and recency compose as before.

## 0.7.11 — 2026-12-11

Deliberation audit for memory: standing claims must stay
supported by their reasoning.

- **Deliberation fields**: records carry `rationale`,
  `alternatives` and `based_on` (the `remember` tool takes all
  three; rationale/alternatives are searchable). Old records
  deserialize with empty deliberation — no migration.
- **`oah memory audit`** flags, advisory only: dangling
  corrections, active decisions with no recorded rationale,
  records resting on unknown or superseded bases, overdue
  intentions still standing, and procedures averaging ≤2/5
  over 2+ ratings that keep being recalled. Superseded records
  are history and are not flagged.

## 0.7.10 — 2026-12-11

Procedure ratings and scope partitioning for memory.

- **Procedure ratings** (`src/memory.rs`): append-only 1-5
  ratings in a sibling `memory.ratings.jsonl`, recorded with
  `oah memory rate <id> <score>`. Only procedures can be rated;
  unknown ids and out-of-range scores are refused. Ranking uses
  the average as bounded evidence — a 5-star procedure outranks
  an unrated twin, a 1-star ranks below it — never enough to
  override relevance.
- **Scope partitioning**: records carry an optional `scope`
  (the `remember` tool takes it too). A run recalls global
  memories plus its own workspace scope's; another project's
  scoped constraints and lessons never steer it. The standing
  brief is scope-filtered the same way. `oah memory search/list
  --scope <name>` inspects one partition; unscoped CLI search
  remains the operator's full view.

## 0.7.9 — 2026-12-11

Tier-aware surface defaults: the prompt profile now resolves by
the catalogue capability tier of the run's model instead of
waiting for an opt-in most frontier runs never set.

- **`[prompt] profile = "auto"` is the default**
  (`src/lean.rs`, `src/config.rs`): frontier-tier models get
  the lean prompt surface; strong/standard/fast tiers and any
  model the catalogue cannot tier keep the standard assembled
  surface — unknown is not evidence of strength. Explicit
  `"standard"`/`"lean"` settings and the `--lean`/`--standard`
  flags always win; unknown values still fail closed.
- **Model-managed context follows the same default**: under
  `auto`, a frontier model gets the context meter +
  `prune_context` tool unless `[context] self_manage = false`
  is set explicitly. Bash-only and the scratchpad stay opt-in.
- Guardrails untouched: gate, sandbox, write scopes, budgets
  and compaction bind exactly as before on either surface.

## 0.7.8 — 2026-12-11

Typed memory: the store now separates what happened from what was
decided, what must hold, and what is still owed — and standing
rules reach every run. Local JSONL as before; no cloud dependency,
no embeddings, no new service. Guardrails unchanged.

- **Memory kinds** (`src/memory.rs`): records carry a `kind`
  (episodic, fact, decision, constraint, intention, procedure),
  classification `tags`, and an optional `due_at` for intentions.
  Records written before kinds existed deserialize as episodic —
  no migration. The `remember` tool takes `kind`, `tags`, and
  `due_in_days`; unknown kinds are refused, never silently stored.
- **Standing brief**: active constraints and intentions due within
  seven days (or overdue) are injected into every run's context
  whether or not they match the task text — a rule the task never
  mentions is exactly the one a run can violate, and a due
  intention is prospective memory arriving. Capped at eight,
  recorded in trace meta, retired by superseding like any memory.
- **Kind-aware recall**: search indexes kind and tags;
  `oah memory search --kind decision` and
  `oah memory list --kind constraint` inspect one kind at a time;
  briefs label each memory with its kind.
- **Secret redaction at write time**: cloud access keys,
  private-key blocks, bearer tokens, and common API-key shapes
  are redacted before any record is appended, whoever the writer
  is — memory is recalled into future prompts, so a credential
  stored there would leak repeatedly. Narrow shapes only;
  ordinary prose is untouched.

## 0.7.7 — 2026-12-11

Model-managed context, opt-in: a per-step context meter plus a
`prune_context` tool, so a strong model drops stale tool output
when it chooses instead of waiting for the fixed compaction
threshold. Off by default; with it off, behaviour is exactly
what it was. No gate, sandbox, scope, budget, or compaction
behaviour changed — compaction remains the backstop.

- **The meter** (`src/selfcontext.rs`, `src/agent.rs`): with
  `[context] self_manage = true` or `--self-manage`, every
  step's system prompt gains one appended line — estimated
  context tokens against the cap with the percentage, the step
  number, cost so far ("cost unknown" for an unpriced model,
  never $0), and how many tool-result entries are prunable
  right now and how many chars they hold. It is runtime data
  appended after the prompt, lean and standard profiles alike;
  neither prompt's constant text changes (the lean word-count
  test still pins the prompt itself).
- **The prune tool** (`prune_context`): `list` enumerates the
  prunable entries (message index, kind, chars, short preview);
  `drop` takes indices plus an optional note and replaces those
  tool-result contents in place with
  `[pruned by model: <note>]`, preserving tool-result
  structure, ids and error flags, and reports entries pruned,
  chars freed, and the new estimated context size. Only
  tool-result contents are prunable; the first message and the
  most recent `keep_recent_messages` are protected. Invalid,
  protected, duplicate and already-pruned indices are reported
  back, never silently ignored, and a second drop of the same
  index is a reported no-op.
- **Surface rules mirror the scratchpad**: the tool is pushed
  before the allowlist filter, so plan mode and bash-only mode
  unoffer it and the loop refuses it there; subagents and team
  members do not inherit it; the trace meta records
  `self_manage_context: true`. It composes with the scratchpad
  (note the facts, then drop the source output) and with
  threshold compaction, which still fires at the same threshold
  if the model never prunes. Docs: `docs/LEAN.md`.

## 0.7.6 — 2026-12-11

Per-request metering, model-aware hooks, and approval provenance
written down as a guardrail. A run can switch models mid-flight,
so run-level records were not enough: every model request and
every lifecycle event now names the model that was actually
running. No gate, sandbox, scope, or cap behaviour changed, and
no model path changed — this is recording, not routing.

- **Canonical model name** (`src/spec.rs`):
  `canonical_model_name` gives one spelling for the same model
  across providers — router paths (`anthropic/claude-sonnet-4-5`),
  vendor prefixes (`anthropic.claude-sonnet-4-5`), dated
  snapshots (`-20250929`), free-route suffixes (`:free`), and
  versioned deployment suffixes (`-v1:0`) all resolve to
  `claude-sonnet-4-5`. Deliberately narrow: it strips wrappers,
  never invents equivalence (`4.5` and `4-5` stay distinct), so
  cost summed by canonical model is never a wrong merge.
- **Per-request metering in the trace** (`src/trace.rs`,
  `src/agent.rs`): every `llm` span's `meta` now records the
  provider and model that served that one request, the canonical
  model, the catalogued context-window size (null when unknown —
  never guessed), and the request's own cost (`cost_usd` null +
  `cost_unknown: true` when unpriced; null means unknown, never
  free). Provider-error spans meter too, and the critic span now
  carries its cost in the span field as well as the meta.
- **Hooks receive the model context** (`src/hooks.rs`,
  `src/agent.rs`, `src/main.rs`): every lifecycle-event payload —
  `pre_tool`, `post_tool`, `run_started`, `run_finished`, and the
  rest, including `eval_finished` — carries `provider`, `model`,
  `canonical_model`, and `context_window_size` for the model
  active at that event, so a hook policy can act on the model
  and its context, not just the tool name. Payload fields an
  event sets itself are never overwritten.
- **Approval provenance is a named guardrail**
  (`docs/GUARDRAILS.md` item 6): approval authority lives only
  where a human wrote it. Hooks exist only as `[[hooks]]` in the
  user's own config — a skill, agent definition, or prompt the
  model can write cannot define one — and a hook can only deny
  (the `pre_tool` exit-2 denial), never approve; exit 0 or an
  "approve" on stdout grants nothing. Sandboxed execution is
  checked like any other execution, never auto-approved for
  having been sandboxed. Pinned by a deny-only hook test.

## 0.7.5 — 2026-12-10

Free-tier providers, wired in honestly. Several providers now
serve real models at $0 within a rate/day allowance; the
catalogue knows them, the pricing table labels them, and a new
guide ranks them with the catches stated plainly. No gate,
sandbox, scope, or cap behaviour changed.

- **New catalogue entries** (`src/spec.rs`): Cerebras
  (`CEREBRAS_API_KEY`), SambaNova (`SAMBANOVA_API_KEY`), and
  NVIDIA NIM (`NVIDIA_API_KEY`) join as OpenAI-compatible
  providers — twenty-one catalogue entries. Groq's stale Llama
  models (they left the free tier in Aug 2026) are replaced by
  the current free set (`openai/gpt-oss-120b`,
  `openai/gpt-oss-20b`, `qwen/qwen3.8-27b`); OpenRouter lists
  its `:free` models and the `openrouter/free` router beside
  the paid routes; Mistral gains `devstral-latest`. Family
  follows the model on every multi-vendor host, so a gpt-oss
  worker and a qwen critic stay cross-family at $0. Capability
  tiers for the new models are conservative, with context
  windows left uncatalogued rather than guessed.
- **Free-tier pricing** (`src/pricing.rs`). Catalogued free
  models (Groq, SambaNova, OpenRouter `:free`) price at $0
  with a `free_tier` label, shown as "free tier ($0 within
  allowance)" in `oah models`. The $0 is scoped to the exact
  free models: paid models on the same provider stay
  price-unknown, and trial/prototyping access (Cerebras,
  NVIDIA NIM) is deliberately not priced as free.
- **Daily-allowance 429s are quota stops**
  (`src/autonomous.rs`). Provider errors already surface the
  status and body; now the free tiers' binding limit — a
  daily allowance stop (Groq requests/tokens per day,
  OpenRouter free-models-per-day) — classifies as a quota
  stop and escalates to `waiting_human` instead of burning
  retries, while a per-minute rate limit stays retryable.
  Pinned by tests with Groq/OpenRouter-shaped 429 bodies.
- **docs/FREE-PROVIDERS.md**: ranked table (allowance, card?,
  models, privacy/training, commercial terms), setup steps
  (your account, key via env or credential store, never chat
  or repo), recommended order Groq → OpenRouter → SambaNova,
  and plain warnings — Mistral/Gemini train on free data,
  Cohere/NVIDIA are eval/prototyping-only, Cerebras is a
  card-required trial. Cloudflare Workers AI is covered via
  the custom provider's base-url override, since its endpoint
  embeds the account id. Linked from the README quick start,
  docs table, and AUTH.md.

## 0.7.4 — 2026-12-10

A Gemini 4 adoption release, plus the fixes a live dogfood run
exposed the same day. The dogfood — `oah auto` building a real
analysis tool over 21 days of scan digests on
`gemini-3.5-flash-lite` — planned well and then hit the
provider's quota limit in the worker wave; completion was NOT
proven and is not claimed. What it proved instead: cost
reporting now prices flash-lite correctly, and a quota death
was recorded nowhere an operator could see. Both are fixed
below. No gate, sandbox, scope, or cap behaviour changed.

- **Gemini 4 catalogue + pricing** (`src/spec.rs`,
  `src/pricing.rs`). The provider catalogue lists the Gemini 4
  family (Hydrogen, Neon, Carbon), Gemini 3.8 Flash, and
  3.5 Flash-Lite with capability tiers and the unified
  1,048,576-token window; the pricing table carries their
  published list prices including implicit-cache rates, so
  Gemini runs report real dollars instead of "unknown" — the
  model live-tested on 2026-12-09 previously matched no price
  prefix at all. Gemini 3.8 Flash's intro price is dated in
  code (it doubles 2027-01-01). The deprecated Argon tier is
  deliberately absent. Cache reads are no longer double-billed
  on APIs that report them inside the prompt token count
  (Gemini/OpenAI-style).
- **Thinking-level control wired to the router**
  (`src/router.rs`, `src/spec.rs`, `src/providers/gemini.rs`).
  Thinking tokens bill at the output rate and at least one
  Gemini 4 tier defaults to `high` when the field is absent, so
  the level is now always chosen from the task class — quick
  `low`, general/long-context `medium`, code/reasoning `high`,
  `xhigh` only after a recorded model-switch escalation —
  clamped to each model's cap (Carbon tops out at `high`) and
  omitted entirely for models not catalogued as supporting it.
  `oah route` dry runs show the level per candidate.
- **Cache-hit reporting** (`src/economics.rs`). Run summaries
  now show the prompt-cache hit percentage beside tokens read
  and dollars saved, with the denominator following each API's
  accounting.
- **Provider-error detail is no longer swallowed**
  (`src/main.rs`, `src/autonomous.rs`). A worker stopping on a
  provider error now records the provider's own error text in
  the auto log, the track's last output, the trace span, and
  the harness-issues list — the classifier learned quota/
  rate-limit/outage wording, which previously matched nothing,
  so three quota deaths left an empty record and a bare
  `provider_error` label. A quota stop now also escalates to
  the human immediately instead of burning the remaining
  attempts (and their exploration tokens) against a wall that
  only time or billing can move.
- **Graph-invariant output capped.** The accumulated graph's
  pre-existing violations no longer dump in full after every
  run; the summary shows the count and the first three, with
  `oah graph check` for the full list.
- **README** leads the quick start with the free-tier
  `gemini-4-hydrogen` zero-cost first run, recommends Neon for
  coding-agent work and Carbon only for the hardest
  long-horizon tasks, keeps 3.5 Flash-Lite as the cheap
  judge/router tier, and warns that free-tier content may be
  used to improve Google's products.

## 0.7.3 — 2026-12-10

A sandbox-hardening release: sandboxed shell commands can no
longer read the user's saved logins by default.

- **Sandbox hides saved credential locations.** In workspace
  mode, the credential locations under `$HOME` — `.ssh`,
  `.aws`, `.gnupg`, `.azure`, `.kube`, `.docker`,
  `.config/gh`, `.config/gcloud`, `.netrc`, and
  `.git-credentials` — are hidden from sandboxed `bash`
  commands. On Linux, bubblewrap overlays them after every
  other bind (empty tmpfs over directories, `/dev/null` over
  files); on macOS, the Seatbelt profile denies read and
  write on them after the general allows. A location that
  contains the working directory or a configured writable
  root is left alone — the user pointed the sandbox there on
  purpose. `[sandbox] credentials = "visible"` opts out for
  workflows that genuinely need a saved login inside the
  sandbox; an unknown value is a hard config error, like an
  unknown mode. The setup banner states the credential state
  (`credentials hidden` / `credentials visible`).

## 0.7.2 — 2026-12-09

A retrieval release: earlier tool output stops being
write-only. Auto runs (and opted-in run/chat sessions) index
every tool result beside the session and give the model a
`search_outputs` tool to pull an earlier output back instead
of re-running the command that produced it, and the harness
issues that v0.7.1 taught auto runs to record get their own
cross-run view, `oah issues`. Verified live against a real
provider (Gemini) the same day. No gate, sandbox, scope, or
cap behaviour changed.

- **Tool-output index (`src/toolindex.rs`).** When attached,
  the agent loop appends every tool result to
  `<session>.toolindex.jsonl` (the store is capped per record
  and recording is best-effort — an index write never fails a
  run) and offers `search_outputs`: keyword search over the
  run's own earlier outputs — tool names, inputs and output
  text — returning bounded excerpts, newest first among
  equals. The search tool's own results are not indexed. On
  for `oah auto` by default (off with `--no-tool-index` or
  `[context] tool_index = false`); opt-in for run/chat with
  `[context] tool_index = true` or `--tool-index`. Subagents
  and team members do not inherit the parent session's index.
  Full outputs still enter context exactly as before — this
  is the retrieval half of the tool-output-index pilot, not
  output compression (see docs/GUARDRAILS.md).
- **`oah issues`.** A read-only view over the harness issues
  recorded by recent auto runs: it scans the sessions
  directory for `<session>.auto.json` state files and lists
  every recorded issue grouped by session, newest first —
  kind, track, round, and the one-line detail — so an
  environment that keeps breaking unattended runs is one
  command, not a folder of state files. `--limit` bounds how
  many sessions are shown (default 10); torn state files are
  skipped, never fatal.

## 0.7.1 — 2026-12-09

A maintenance release from a prompt-and-memory audit: the
built-in prompts say less and mean it, unattended runs report
environment problems as their own class of failure, and the
lessons store corrects itself instead of accumulating
contradictions. No gate, sandbox, scope, or cap behaviour
changed.

- **Unhobbled prompts.** The audit removed the last booster
  wording from the built-in prompts and pinned the lean
  prompt's wording rules with a test: no IMPORTANT / MUST /
  CRITICAL boosters, no "double-check your work"-style
  rituals. The mechanical verification machinery (check
  commands, `[[checks]]`, the fresh-context verifier) is
  untouched — it is tooling, not wording. Auto mode now also
  states the real caps to the planner and to each worker once,
  in plain words (`AutoCaps::model_note`), so plans are made
  inside the limits; deliberately not a countdown — remainders
  are never re-stated mid-run.
- **Harness issues in `oah auto`.** When a delegated run fails
  in a way that names the environment — a missing file, a dead
  credential, a tool failing, an MCP server unreachable, or
  the provider call itself erroring — the run records a
  structured harness issue on its state (`harness_issues`,
  deduplicated, persisted in `<session>.auto.json`), and the
  end-of-run summary lists them separately from the work's own
  failures. A `waiting_human` stop with no recorded block is
  recorded too: the operator gets a nameable problem instead
  of a silent stall.
- **Lessons memory hygiene.** Candidates are corrected in
  place: new evidence for the same (kind, key) carrying
  different text replaces a candidate's text on the same
  lesson (and is reported by the capture report) instead of
  storing a conflicting duplicate; an established lesson's
  text is never rewritten. Every lesson now carries
  provenance (`origin` — the run mode and task that produced
  it; older stores load with an empty origin), shown by
  `oah learn`. The `remember` tool's description states the
  matching rule for memory facts: a one-off task order is a
  decision for that run, not a standing preference, and must
  not be stored as one. (Lesson capture already derived
  candidates only from hard trace signals, never from task
  text; the rules are now written down in the lessons module
  docs and `docs/DISCOVERY.md`.)
- **Skill loading.** Discovery warns loudly when a skill
  file's frontmatter exceeds 64 KB
  (`skills::MAX_FRONTMATTER_BYTES`) — the size past which
  some harnesses refuse to load a skill at all, silently. oah
  still loads the skill; the warning names the skill, the
  path, and the size, so the file gets trimmed instead of
  vanishing somewhere else.
- **Docs.** New `docs/GUARDRAILS.md`: the never-strip list
  for future simplification passes (the human-only gate, the
  OS sandbox, write-scope enforcement, caps +
  proof-of-completion, honest checks, human waits), what a
  pass may remove, and one considered-and-not-adopted idea —
  a queryable tool-output index — with the gate it would have
  to pass: billed cost per successful task must fall,
  measured before and after. `docs/AUTONOMOUS.md` documents
  the caps note and the harness-issues list.

Tests: 527 passing (518 at 0.7.0), 1 ignored — including new
coverage for the caps note, the harness-issue classifier,
dedupe, summary rendering and persistence, candidate
correction in place on both the capture and diagnose paths,
lesson provenance, the frontmatter size warning, the
remember-tool rule, and the lean prompt's wording rules.

## 0.7.0 — 2026-12-05

- **Lean runs: a smaller surface for strong models (opt-in).**
  Three independent features, all off by default, in
  `docs/LEAN.md`. (1) **Lean prompt profile**
  (`[prompt] profile = "lean"` / `--lean`): the assembled system
  prompt (skills listing, project instructions, lessons) is
  replaced by one short descriptive prompt of 210 words that
  states what the runtime is and leaves approach, tool choice
  and bookkeeping to the model; a governing spec, the
  scratchpad section and the plan-mode note still ride along.
  (2) **Bash-only mode** (`[tools] mode = "bash-only"` /
  `--bash-only`): the model is offered the `bash` tool and
  nothing else — setup registers no external tools and spawns
  no MCP servers, the definition allowlist is exactly `["bash"]`,
  and the loop refuses any other call; the approval gate, OS
  sandbox, write scopes, budgets and hooks are unchanged.
  (3) **Session scratchpad** (`[context] scratchpad = true` /
  `--scratchpad`): a working-context file beside the session
  file (`<session>.context.md`) whose contents ride in the
  system prompt at every step, maintained by the model through
  a `scratchpad` tool (or any file tool, or shell redirection
  in bash-only mode); it persists with the session, so a resumed
  session finds its notes as they were left. Unknown
  `[prompt]`/`[tools]` values are startup errors (fail-closed).
  Runs record `prompt_profile`, `bash_only` and `scratchpad` in
  the trace meta. Measured on this repo's own setup, the
  composed lean + bash-only surface is ~450 estimated tokens of
  fixed overhead against ~990 for the standard surface.
- **Autonomous mode — `oah auto "<task>"` runs until done.**
  A completion-driven driver over the existing engines: the
  planner decomposes the task into a track graph (the swarm
  plan's `blocked_by` frontier, declared ownership enforced as
  worker write scope), the ready frontier runs as parallel
  delegated worker subagents (per-subtask router picks apply,
  retries included), a failed track retries with a changed
  approach up to a per-track attempt cap (default 3), and when
  all tracks are done the run verifies completion against
  evidence — a `--check` command, the configured `[[checks]]`,
  or a fresh-context verifier agent — never on the lead's
  say-so. A failed verification replans from the gaps into the
  next round (default cap 8 rounds). The run stops only for
  three honest reasons: verified completion (exit 0, the only
  success); `waiting_human` — a worker's step blocked on an
  out-of-band human action (the humanwait machinery, recorded
  in the session and resumable), a declared human-only track,
  a human-only gate denial, or a track that exhausted its
  attempts and needs a human decision — with independent
  branches always finishing first; or a cap stop (rounds, the
  run's token/cost budget, or the wall clock, default 3600s)
  that names the cap and states the task is NOT complete. Caps
  are configurable via flags and a new `[auto]` config section
  and are printed before any model spend. Run state persists
  beside the session (`<session>.auto.json`) after every
  transition; `oah auto --resume <session>` answers the pending
  ask (step blocks retry the blocked command through the
  registry, as in run/chat resume) and keeps driving, and caps
  are re-read at resume so a raised cap continues the same run.
  Also reachable as `oah run --until-done "<task>"` and as
  `/auto <task>` inside `oah chat`. Existing modes are
  unchanged. See docs/AUTONOMOUS.md.

## 0.6.1 — 2026-12-05

- **MCP servers from other tools are picked up automatically.**
  At run/chat/loop/orchestrate setup, servers discovered from
  Claude Code (`~/.claude.json` top-level and the current
  project's entry, `./.mcp.json`), Cursor, Codex, and VS Code
  configs are loaded in memory alongside `[[mcp.servers]]` — no
  manual `oah discover --import` needed, and nothing is written
  to `oah.toml`. Each pickup prints a stderr notice naming the
  server and its source; a server that fails to connect reports
  name + source + error and registers zero tools. A configured
  server wins over a discovered one of the same name. Opt out
  with `[mcp] auto_discover = false`. The §2 import safety rules
  (secrets as `${VAR}` references only) apply unchanged.
- **Discovery correctness fixes.** Servers a source marks
  disabled (`"disabled": true`, Codex `enabled = false`, or a
  Claude project's `disabledMcpServers`) are now skipped with a
  warning instead of being imported and loaded. Per-project
  servers in `~/.claude.json` are project-scoped:
  `oah discover --import` no longer writes another project's
  servers into this project's `oah.toml` (they are reported as
  skipped, with their project named). HTTP headers oah cannot
  carry (anything but `Authorization: Bearer ${VAR}`, including
  literal token values) are reported by name instead of being
  silently dropped.
- **`oah init` template fixed.** The generated `oah.toml` now
  documents the real `[[mcp.servers]]` shape; the old commented
  `[mcp]` command/args block defined no server and failed
  silently. A config file still carrying that legacy shape now
  gets a loud startup warning naming the fix.

## 0.6.0 — 2026-12-04

- **Human waits.** A bash step blocked on an out-of-band human
  action — the classic case is an interactive sign-in wall
  (`Reauthentication failed. cannot prompt during
  non-interactive execution. Please run: gcloud auth login`) —
  is now detected by a conservative classifier (gcloud, AWS
  SSO, Azure, GitHub CLI, Docker, npm, and the generic
  reauthentication phrasings; ordinary failures never classify)
  instead of surfacing as an ordinary tool error. In chat, the
  harness pauses with a panel naming the exact action: Enter
  retries the original command automatically, `skip` continues
  without the step, `abort` ends the run; a re-block
  re-presents the panel up to 3 times, then pauses. In `run`,
  `loop`, and `orchestrate` the run ends with a distinct
  `waiting_human` status — recorded in the session file, the
  trace, the outcomes ledger (with `blocked_command` /
  `human_action`, counted as neither success nor failure), and
  the artifact bundle — and resuming the session
  (`oah sessions resume`, `oah chat --resume`,
  `oah run --resume`) surfaces the pending action and retries
  the step on confirmation; with no terminal it prints the
  action and leaves the wait pending rather than hanging. The
  model sees the step as PAUSED (or SKIPPED), never as a
  failure to retry or work around. The harness never runs the
  login itself and never asks for, sees, or stores credentials.
  New `human_wait` lifecycle event; see docs/HUMAN-WAITS.md.
  Found in verification and fixed along the way: the chat REPL
  held the stdin lock for its whole lifetime, which deadlocked
  the panel's answer read in a real terminal — the REPL (and
  `/grill`) now take the lock per line.
- **Prompts own the terminal.** The approval gate's "[y/N]"
  question could be buried by the step spinner — the spinner's
  text was the full tool label, which wrapped across lines its
  one-line erase could not clear and flooded the screen, and
  the gate printed outside the spinner's clear/redraw protocol
  (user report: "it is not taking my answer"). Now the spinner
  line is fitted to the terminal width at paint time; while
  any blocking prompt waits (the gate, the human-wait panel),
  every spinner is suspended — "waiting for the human" is a UI
  state, a spinner born during the wait starts paused, and
  `redraw` never repaints over a prompt — so the question
  stays the last line on screen. On a unix TTY the gate also
  reads a single keypress (hand-rolled termios in the tree's
  FFI style, restored verbatim on drop): y/Y allows, any other
  character key, Esc, or Ctrl+C denies, escape sequences are
  drained and ignored — no Enter needed. Pipes and Windows
  keep the line-based read, and the deny-on-anything-else
  contract is unchanged everywhere.

## 0.5.0 — 2026-12-04

- **Zero-warning build.** The tree now compiles with no
  compiler warnings on Linux or macOS: the sandbox backend
  variants and the Linux-only `PATH` lookup are gated to the
  platforms that construct/use them, a never-read `Team`
  field left over from the worktree-isolation build was
  removed, and a handful of unused imports, unneeded `mut`
  bindings, a dead initial assignment, and a redundant
  manifest field were cleaned up. No behavior change.
- **Sessions browser.** `oah sessions` lists the chat
  sessions in the sessions directory, newest first, numbered
  from 1: last-modified time, message count (the count a
  resume would replay, rewinds included), a one-line snippet
  of the first user message, and the file name. A corrupt or
  partial session file is listed with an unknown count
  instead of being dropped or crashing the list; an empty
  directory is a clear "no sessions yet". `oah sessions
  resume <n>` continues a session in chat, and
  `oah chat --resume <n>` accepts the same numbers — an
  existing path always wins over a number, and an
  out-of-range number fails with the valid range named.
  Chat start now names the session's number
  ("this is session #N — resume it later with:
  oah sessions resume N", stderr) when the session lives in
  the sessions directory.
- **Built-in code index.** Inside a Git repository, `oah run` /
  `oah chat` now build or refresh a tree-sitter index of the
  repo (Rust, Python, JavaScript/TypeScript/TSX, Go, Java):
  symbol definitions, reference/call sites, imports resolved
  to files, file dependencies, and the HTTP surface (routes +
  outbound client calls). Refresh is incremental by content
  hash — only changed files re-parse — and a first build
  prints a one-line stderr notice with file/symbol counts.
  The agent gets three tools automatically when an index
  exists: `code_map` (a PageRank-ranked, character-budgeted
  repo map with optional focus), `code_search` (definitions
  and callers of a symbol), and `code_deps` (file/symbol
  dependency relations, both directions). New CLI: `oah code
  index|map|search|deps`. Opt out with `--no-code-index` or
  `[code] code_index = false`; caps and the map budget live
  in the same `[code]` section. Resolution is name-based in
  documented tiers — an ambiguous name resolves to nothing
  rather than to every candidate. The index is its own store,
  deliberately not part of the Agent Graph (derived cache
  data vs. provenance). Design, per-language depth, and
  limits: docs/CODE-INDEX.md. New dependencies: tree-sitter
  and the six grammar crates (Rust, Python, JavaScript,
  TypeScript, Go, Java) — a real AST was the point of the
  feature; the grammars are C sources compiled by the
  existing cc-based build path and add no runtime services.

## 0.4.0 — 2026-12-04

- **Prompt caching (Anthropic).** Requests now carry
  `cache_control` breakpoints — the last system block, the
  last tool definition, and a rolling breakpoint on the last
  message — so the resent conversation prefix is billed at
  the cache-read rate instead of full input price. Usage
  parsing and cache-aware pricing already existed; the
  breakpoints were never requested. `prompt_cache = false`
  in `oah.toml` restores the previous wire shape exactly.
  One existing integration test's system-shape assertion was
  updated to the new deliberate shape (array form carrying
  the breakpoint; the OAuth identity contract is unchanged).
- **Checkpoints & rewind.** A checkpoint opens before every
  run / chat turn; the tool layer snapshots a file's pre-edit
  bytes on first `write`/`edit` touch (5 MB/file, 200
  files/checkpoint, 20 checkpoints kept per session store).
  `oah rewind [--list] [<id>] [--session <file>]` restores
  files; chat `/rewind` also truncates the conversation,
  recorded as a session event so resume replays the
  truncated history. Restores refuse a checkpoint whose
  recorded paths escape its root. Shell-command changes are
  not tracked — stated by every rewind, same as the field's
  reference behaviour. Disable with `checkpoints = false`
  or `--no-checkpoints`.
- **OS sandbox for shell commands.** `[sandbox] mode =
  "workspace"` (or `--sandbox workspace`): `bash` runs under
  bubblewrap (Linux) or a generated Seatbelt profile via
  `/usr/bin/sandbox-exec` (macOS) — workspace + `/tmp` +
  configured `writable` roots writable, everything else
  read-only, network off unless `network = true`. Composes
  with the human-only gate (gate first). Fail-closed: no
  backend → the command is refused, never run bare; an
  unknown mode is a startup error. Covers the `bash` tool
  only; no Windows backend yet.
- **Write-scope enforcement.** Declared ownership is now
  enforced in the tool layer, not only partitioned after the
  fact: `oah run --scope <glob>` (repeatable) and orchestrate
  build contracts (contract ownership ∪ swarm track files,
  build registry only) refuse `write`/`edit` outside the
  scope, with lexical path normalization against `..`
  traversal. The surgical partition remains as the sensor.
- **Plan mode.** `oah run --plan` and chat `/plan [on|off]`:
  read-only tools (read, grep, glob, ls, skill) enforced at
  three layers — definition allowlist, a plan registry that
  human-only-blocks the rest, and the agent loop itself
  (which covers interactive sessions). The system prompt
  asks for a plan; nothing on disk changes.
- Research: `docs/research/landscape-and-gaps-2026-12-04.md`
  records the December 2026 landscape refresh, the gap
  analysis behind the five features above, and what was
  deliberately skipped (session fork, MCP OAuth, daemon
  mode, cache keepalive pings, editor integration) and why.
  `docs/GAPS.md` gains entries 12–16.

## 0.3.3 — 2026-12-03

- **Fix (macOS): data-dir resolution.** Every oah store
  resolved its location through the `dirs` crate, which
  honors `XDG_DATA_HOME`/`XDG_CONFIG_HOME` only on Linux —
  on macOS it always uses `~/Library/Application Support`,
  so tooling (and tests) that isolate the data dir via XDG
  silently wrote and read different locations, and
  discovery recorded no graph nodes under an isolated dir.
  A single shared paths helper now honors an absolute XDG
  value on every platform; when unset, the platform default
  is unchanged, so no existing data moves. CI runs on macOS
  again and is green on both platforms.
- **Artifacts, diagrams, stats** (see `docs/ARTIFACTS.md`):
  every completed run now leaves an artifact bundle in the
  data dir (`artifacts/<run-id>/`) — a self-contained
  `report.html` (inline CSS, all run content HTML-escaped;
  run content is untrusted) and `report.md` with the task,
  model decisions with reasons, the step timeline, files
  written, checks, critic/two-axis verdicts, the surgical
  scope partition, tokens/cost (unknown stays "unknown"),
  and the lessons the run produced. `oah artifacts` lists
  bundles; `oah artifacts show <id>` prints one. Generation
  is best-effort — a warning, never a run failure. Diagrams:
  `oah graph export [--session <id>] --format mermaid|dot`
  renders the Agent Graph with sanitized, capped labels;
  `oah map show --mermaid` appends the plan map as Mermaid;
  a new `diagram` agent tool sanity-checks and saves Mermaid
  sources into the run's bundle. Stats: `oah stats
  [--days N]` rolls up the outcomes ledger (runs, strong
  success rates) and traces (tokens, cost — unknown-cost
  runs counted apart, never as $0).
- **CI + packaging**: a per-push CI workflow (build, test,
  clippy with warnings as warnings; no fmt gate — the tree
  is not fmt-clean yet), a multi-stage `Dockerfile`, and
  `packaging/` drafts for Homebrew (formula with the
  release's SHA256SUMS) and winget (manifest set), with the
  remaining manual steps documented in
  `packaging/README.md`.

## 0.3.2 — 2026-12-03

- **Outcome-fed routing** (see `docs/ORCHESTRATOR.md`,
  "Outcome-fed routing"): the router now learns from results.
  Every finished run appends one record to `outcomes.jsonl` in
  the data dir — provider, the model the run started on, the
  router's task class (or `unrouted` for manual/pinned picks),
  completion, check counts, critic and eval verdicts, and
  provider-error switches — extracted deterministically from
  trace facts at the lessons loop's capture points (run/chat
  end, loop cycles, subtask completions, verify). Aggregated per
  (provider, model, class) into strong successes / strong
  failures (weak-evidence runs count in totals only), the track
  record may reorder candidates **within a fit group** once a
  (model, class) has ≥ 3 strong outcomes: proven candidates
  order by strong success rate against a neutral 0.5 for the
  unproven, and a model with ≥ 2 provider-error switches in its
  last 10 runs is demoted below equally-fitting reliable ones.
  Outcomes never change eligibility, cross fit groups, override
  the budget, a pin, or a `/model` choice. The evidence is
  attached to every decision record and stated in the reason;
  `oah route` shows it per candidate, `oah models` prints the
  track-record table, and `oah doctor` counts models with track
  records. No ledger = decisions byte-identical to before.

## 0.3.1 — 2026-12-03

- **Rich CLI UI** (see `docs/UI.md`): a hand-rolled
  presentation layer (`src/ui.rs`, zero new dependencies) —
  semantic color roles, glyphs with ASCII fallbacks, panels,
  ANSI-aware tables, trees, chips, humanized numbers, an
  stderr spinner + live step log. Rich rendering is TTY-only:
  piped output stays byte-for-byte the legacy plain text
  (asserted by `tests/ui_cli.rs`). Highlights: startup banner
  and run-summary panels for `run`/`chat`, provider-error
  panels, `doctor` as a status panel, `skills list` and team
  roster/board as tables, sectioned `discover`, lesson cards
  in `learn`, verdict panels and a color-coded surgical
  partition in `verify`, the orchestrate phase timeline with
  SHIP/BLOCK verdict panels, swarm frontier waves, two-axis
  review panels, `/grill` rounds, and the wayfinder map as a
  tree. Opt-outs: `NO_COLOR`, `OAH_NO_COLOR`, `TERM=dumb`,
  and a global `--no-color`; `OAH_ASCII=1` forces ASCII
  glyphs. New small commands: `oah graph summary` (counts +
  invariant status) and `oah ui preview` (one of each
  element, no agent run). No behavior changes: same
  commands, exit codes, and semantics — presentation only.

## 0.3.0 — 2026-12-03

- **Skills & workflow milestone** (see
  `docs/SKILLS-AND-WORKFLOW.md`): seven built-in skills written
  for this harness — coding discipline, deep-module design,
  evidence-first debugging, domain modeling, architecture
  review, PR bodies, and test-driven development — plus five
  core adaptations:
  - `oah diagnose` + a red-capable preflight for `oah loop`
    (a passing or unrunnable check refuses the run before
    cycle 1); hypotheses recorded as graph nodes off a Failure.
  - Two-axis critic (Standards × Spec, reported side by side,
    never merged) in orchestrate's review phase and
    `oah verify --review`, with a shipped the smell baseline
    (`docs/code-smells.md`); the ship gate requires both axes.
  - Lessons dispositions (check / standard / pointer / prune)
    proposed at promotion and applied via `oah learn --apply`
    under per-kind verification; `NodeType::Lesson` graph nodes.
  - Surgical gate: diffs partitioned in-scope / incidental /
    out-of-scope against declared ownership in verify and
    orchestrate; `[verify] surgical = "fail"` makes it a gate.
  - Frontier engine: `blocked_by` edges on swarm tracks and
    team board tasks, wave scheduling with a frontier report,
    `/grill` decision-frontier rounds in chat, and `oah map`
    wayfinder maps as graph subgraphs.
  - Small items: planner assumption-surfacing (open questions
    block Plan→Build), contract `## Testing decisions` /
    `## Out of scope` sections under `--require-spec`, the gate
    handoff wizard (fixed template, `bash -n`-verified), skill
    invocation modes + `oah skills lint`, steering-file hygiene
    in `oah discover`, and memory supersedes/commit refs.

- **Discovery & Self-Improvement milestone** (see
  `docs/DISCOVERY.md`):
  - `oah discover [--import]`: finds MCP servers in Claude Code
    (`~/.claude.json`, `./.mcp.json`), VS Code / Copilot
    (`.vscode/mcp.json`), Codex (`~/.codex/config.toml`), and
    Cursor configs, and reports them (env names only, never
    values). `--import` appends new servers to `./oah.toml` —
    deduped by name, append-only, and secret-looking env values
    are imported as `${VAR}` name references, never copied. The
    stdio MCP client now expands `${VAR}` env references at
    spawn, so imported servers run as configured.
  - Skill discovery also scans `./.claude/skills`,
    `./.agents/skills`, `~/.claude/skills`, and `~/.agents/skills`
    (oah's roots keep precedence; `oah skills list` shows each
    skill's source root).
  - AGENTS.md support: `./AGENTS.md` (fallback `./CLAUDE.md`,
    then `./GEMINI.md`) is loaded into the system prompt as a
    bounded project-instructions section and recorded in the
    trace meta (`instructions_file`). `oah doctor` reports the
    instruction file and ecosystem counts.
  - Discoveries (MCP servers, skills, instruction files) are
    recorded in the Agent Graph as `discovery` nodes with stable
    ids — re-discovery updates in place.
  - Lessons loop (`oah learn`): candidate lessons are extracted
    deterministically from run traces (check failed-then-fixed,
    critic BLOCK, gate denial, eval failure) and promoted to
    established only on positive confirming evidence from a later
    run; gate-denial lessons stay candidate-only by design. Only
    established lessons (max 5, bounded) are injected into
    prompts.
  - New `remember` tool: the agent can store a durable fact to
    the memory store + Agent Graph (provenance-held), through the
    normal gate review but never human-only.

## 0.2.4 — 2026-12-03

- **Security fix: human-only gate evasion.** The gate matched
  human-only command patterns as literal text, so a command re-issued
  through a wrapper (e.g. a Python subprocess call spelling the
  command as data) slipped past and executed — found live when a
  wrapped `git push` went through despite the gate. Pattern matching
  now normalizes separators before matching; adversarial re-runs
  (direct, bare, and wrapped pushes) are all denied.
- **Fix: MCP tool schemas on Gemini.** Gemini accepts only its
  OpenAPI Schema subset in function declarations and rejected MCP
  servers' richer JSON Schemas with a 400. MCP tool schemas are now
  sanitized to the subset before being sent.
- Full live feature-verification matrix (24 items: MCP, routing,
  swarm, teams, compaction, resume, gates, hooks, verify, evals) in
  `docs/live-verification-2026-12-03.md`.

## 0.2.3 — 2026-12-03

First live-model verified release — the full suite (run, streaming,
tool use, delegation, orchestrate, teams, loop, eval, router, skills)
passes against a real Gemini model. The live runs found two bugs the
mock suite could not:

- **Fix: Gemini multi-step tool use.** Gemini attaches a
  `thoughtSignature` to function calls and requires it back on the
  next request; the adapter dropped it, so every multi-step Gemini
  task failed on its second step with a 400. `Content::ToolUse` now
  carries the signature and the Gemini adapter round-trips it.
- **Fix: router mode with no named provider.** With
  `[models] mode = "router"` and a candidate pool but no provider
  named anywhere, setup demanded the default provider's credential
  and failed before routing. The session provider/model now seed
  from the first pool candidate; explicitly named providers are
  unchanged.

## 0.2.2 — 2026-12-03

- **Fix: Anthropic subscription (OAuth) chat calls.** Requests made
  with a login token now follow the Claude Code contract the Messages
  API enforces for subscription auth: the system prompt is sent as an
  array whose first block is the Claude Code identity line (the
  harness prompt follows as its own block), `anthropic-beta` carries
  both `claude-code-20250219` and `oauth-2025-04-20`, the
  `claude-cli` user-agent and `x-app: cli` headers are sent, and the
  request URL carries `?beta=true`. API-key requests are unchanged.
- **Diagnosability:** when a turn stops with `provider_error`, chat
  and run now print the provider's own error detail under the stop
  line; provider error bodies are capped at 2,000 characters.

## 0.2.1 — 2026-12-03

- **Fix: Anthropic OAuth login exchange.** The token exchange now
  sends the `state` half of the pasted `code#state` string back to
  Anthropic, as the flow requires, and posts the exchange (and the
  token refresh) as JSON — the console token endpoint rejects
  form-encoded bodies with `400 invalid_request_error`
  ("Invalid request format"). Paste the login code whole; a code from
  an earlier login attempt is now rejected locally with a clear
  message instead of a cryptic server error. Codex and Google
  exchanges are unchanged.

## 0.2.0 — 2026-12-03

- **Agent Teams** (`[team]`, off by default): named agents with their own
  model, budgets, and transcripts; a mailbox (note / ask / follow-up /
  stop) delivered at step boundaries; a shared blackboard and task board;
  per-agent git worktree isolation on `oah-team/<name>` branches; chat
  surfaces (`/agents`, `/focus`, `/ask`, `/board`, `/teamstop`) and a
  read-only `oah agents` CLI.
- **Three-pillars provisioning**: every team agent spawns with a recorded
  ACCESS / KNOWLEDGE / TOOLS record, rendered into its own system prompt;
  inspect with `oah agents --provision <name>`.
- **`oah loop`**: run → check → fix cycles until a check passes, with
  max-cycle and total-budget stops and a `--watch-pr` recipe for CI.
  A cycle blocked on a human-only action stops the loop and says so.
- **Skills**: general SKILL.md discovery with an on-demand `skill` tool
  and `oah skills list`.
- **Model routing + auto-decision router**: `[models]` primary/fallback
  with failure-triggered switching, and `mode = "router"` — a
  deterministic task classifier scores catalogue models by fit, price,
  and context window; `oah route "<task>"` dry-runs the decision.
- **Orchestrator**: real swarm fan-out (workers + verifiers, verifier
  BLOCK stops the Ship gate), per-role model pins, optional
  model-written compaction summaries.
- **MCP**: streamable-HTTP transport alongside stdio (bearer token from
  an env var); Playwright MCP wiring documented and verified.
- **Streaming**: Bedrock Converse (event-stream codec) and OpenAI
  Responses now stream like the other formats.
- **Events/hooks**: 10 lifecycle events in every trace; `[[hooks]]`
  shell commands, with `pre_tool` exit 2 denying the call.
- **TLS trust**: the shared HTTP client trusts webpki roots ∪ the OS
  native root store, so SSO / corporate-proxy machines can log in;
  auth errors print the full cause chain.
- **Distribution**: release workflow builds Linux, macOS (Apple
  Silicon + Intel), and Windows binaries on every `v*` tag.

## 0.1.0 — 2026-11-30

First release.

- **Agent loop** (tokio): model → tools → repeat, with streaming
  (Anthropic, OpenAI Chat), JSONL session persistence and resume,
  deterministic context compaction, and subagents (`task` tool) with
  their own context/step caps and nested traces.
- **Tools**: bash (argv or shell form, timeouts), read, write, edit
  (exact-match), grep, glob, ls — all results budget-capped.
- **Providers** (18 catalogue entries, 5 wire formats): Anthropic
  (Messages), OpenAI (Chat Completions + Responses), OpenAI Codex
  backend, Google Gemini, AWS Bedrock (Converse), Azure OpenAI,
  Mistral, Cohere, xAI, DeepSeek, Groq, Together, Fireworks,
  OpenRouter, Perplexity, Ollama, custom OpenAI-compatible endpoints,
  and a scripted fake provider for tests/demos.
- **Auth frameworks for every provider**: credential-resolution chain
  (config → env → 0600 credential store → provider mechanisms);
  OAuth 2.0 + PKCE login for Anthropic and Codex-style OpenAI, plus
  bring-your-own-client Google OAuth, with automatic refresh; the full
  AWS credential chain (env, shared files, SSO cache, IMDS) with a
  from-scratch SigV4 signer; Azure Entra ID (client credentials,
  Azure CLI, managed identity); Google ADC (authorized-user and
  service-account flows). `oah auth login|status|list|logout|set-key`.
- **Harness-engineering controls**: attempt limits, consecutive- and
  same-failure circuit breakers, token/cost budgets (unknown price
  stays unknown), spec gate, human-only list enforced in the tool
  layer, cross-family critic with a startup invariant, honest checks
  with checked-counts and a canary self-test, and the revert test
  (`oah verify --revert-test`).
- **Traces** in OpenAgentEval's canonical format, verified by grading
  an exported trace with the real `oae replay` CLI.
- **Research**: docs/LANDSCAPE.md (field survey with verified numbers,
  pi/oh-my-pi study, harness-engineering literature synthesis) and
  docs/GAPS.md (each gap mapped to its closing feature).
- 44 tests pass (35 unit + 9 integration against mock HTTP servers).
  No real model calls were made during development — no API keys
  exist in the dev environment; see the README's honest limits.
