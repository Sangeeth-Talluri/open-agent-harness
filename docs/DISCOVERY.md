# Discovery & Self-Improvement

The harness improves the longer it runs on a machine: it finds the
tools and instructions the user already has, remembers what it
learns, and — carefully, with evidence — gets better at not
repeating mistakes. This document is the exact contract: what is
scanned, what is copied, what is learned, and what is *not*
claimed.

Four pieces:

1. **Ecosystem discovery** (`oah discover`, `--import`) — MCP
   servers, skills, and instruction files from other tools.
2. **Graph-recorded discoveries** — everything found is written
   to the Agent Graph as `discovery` nodes.
3. **Lessons** (`oah learn`) — a candidate → established learning
   loop over hard trace signals.
4. **The `remember` tool** — the agent's own memory write path.

## 1. What is scanned

### MCP server configs

| Source | File | Format notes |
|---|---|---|
| Claude Code | `~/.claude.json` | top-level `mcpServers`, plus each project's `mcpServers` under `projects` |
| Project MCP file | `./.mcp.json` | `mcpServers` |
| VS Code / GitHub Copilot | `./.vscode/mcp.json` | servers under `servers` (current) or `mcpServers` (older files); both are read |
| Codex | `~/.codex/config.toml` | `[mcp_servers.<name>]` tables: `command`/`args`/`env`, or `url` + `bearer_token_env_var` |
| Cursor | `~/.cursor/mcp.json` | `mcpServers` |

Each entry is normalised to oah's `[[mcp.servers]]` shape: a
stdio server (`command` + `args` + `env`) or an HTTP server
(`url`, plus `bearer_env` when the source names a token variable —
Codex's `bearer_token_env_var`, or an
`Authorization: Bearer ${VAR}` header). Entries with neither a
command nor a URL are skipped with a warning. Malformed files are
skipped with a warning; a missing file is normal and silent.

Entries a source marks disabled are skipped with a warning —
`"disabled": true` in JSON configs, `enabled = false` in Codex,
or a name in a Claude project's `disabledMcpServers` list. A
server its owner turned off is never imported or loaded.

oah's HTTP client carries no headers beyond the bearer token, so
any other header a source config sets (and any literal, non-`${VAR}`
`Authorization` value) is reported by name in the scan warnings —
never silently dropped, and a literal token value is never
copied anywhere.

Per-project servers in `~/.claude.json` belong to their project:
the scan *reports* every project's servers, but import and
automatic pickup (below) only ever take the servers whose project
matches the current directory (compared after canonicalisation,
so symlinked spellings of the same directory match). One
project's servers never land in another project's `oah.toml` or
runs.

`oah discover` scans these sources read-only. Separately, at
every run/chat/loop/orchestrate start, the servers configured in
oah's own `oah.toml` are also recorded as discoveries (source
`oah-config`).

### Automatic pickup at run start

No manual step is needed for the servers above to work in oah.
At every run/chat/loop/orchestrate setup, after the configured
`[[mcp.servers]]` are loaded, the harness scans the same sources
and loads — **in memory only** — every discovered server that
applies to the current project and is not already configured
under the same name (a configured server always wins). Each
pickup prints a stderr notice:

```
[oah] mcp: auto-discovered 'filesystem' from Claude Code (~/.claude.json) — not in oah.toml
[oah] mcp: `oah discover --import` makes auto-discovered servers permanent; [mcp] auto_discover = false in oah.toml turns auto-discovery off
```

Nothing is written to `oah.toml` by pickup: the source configs
stay the source of truth, so removing a server from Claude Code
removes it from oah at the next run. The env safety rules of §2
apply exactly as for import — secret-looking values become
`${VAR}` references, expanded from the process environment at
spawn; references stay references. A discovered server that
fails to connect is reported with its name, its source, and the
error, and registers zero tools — the same fail-closed behaviour
as a configured server. Scan warnings (malformed files, disabled
servers, uncarriable headers) are printed at setup too.

Opt out with `[mcp] auto_discover = false` in `oah.toml`.
`oah discover --import` remains the explicit form: it appends
the servers to `oah.toml` permanently, under the rules of §2.

### Skill roots

Skills are `SKILL.md` directories (the same format everywhere).
Discovery scans, in precedence order — first definition of a name
wins, later ones are reported as shadowed:

1. `./.oah/skills/` (project, oah)
2. `./skills/` (project, oah)
3. `./.claude/skills/` (project, Claude Code)
4. `./.agents/skills/` (project, shared agents dir)
5. `~/.config/oah/skills/` (user, oah)
6. `~/.claude/skills/` (user, Claude Code)
7. `~/.agents/skills/` (user, shared agents dir)

`oah skills list` prints each skill with its source root.

### Instruction files

At run/chat/orchestrate/loop start, the first present file wins:

1. `./AGENTS.md`
2. `./CLAUDE.md`
3. `./GEMINI.md`

Its content is appended to the system prompt as a delimited
section (`--- Project instructions (AGENTS.md) ---` …), bounded
to 8,000 characters with any truncation explicitly marked in the
section. The loaded file's name is recorded in the trace meta as
`instructions_file`. An unreadable file warns and is skipped — it
never fails a run.

`oah audit-files [--cwd <dir>]` audits every context file a
project carries — the three above plus `./.claude/CLAUDE.md` and
`./.cursorrules`, shallow — for bloat past a lean ~200-line
budget (with approximate token cost), lint/format and generic
advice leaked into prose, duplicated lines within and across
files, and long inlined procedures that belong in a skill. Each
finding names where the content should live instead (linter
config, skill, test/hook/permission, archive). Advisory only:
exit 0, nothing edited, no model calls.

The same command can pin those files by content, offline:
`oah audit-files --write-lock` writes `.oah/agent-files.lock`
with a SHA-256 of each discovered context file (one
`<sha256>  <path>` line per file; commit the lock), and
`oah audit-files --verify-lock` recomputes the hashes and
reports each file as `ok`, `missing` (locked, not on disk),
`differing` (hash changed, or unreadable), or `unverified`
(present but not in the lock). Unlike the audit, verify is a
gate: missing or differing exits non-zero, so CI fails when
instruction bytes change without the lock being regenerated
in the same reviewed change; unverified is reported loudly
but does not fail the gate alone. A missing or malformed
lock is an error, never a pass, and lock entries naming a
path outside the audited set are rejected, never followed.
The hash proves the bytes match what was locked; it does not
judge whether the locked text itself is safe.

## 2. Import safety rules

`oah discover --import` appends newly found MCP servers to
`./oah.toml` (created when absent). The rules are strict:

- **Append-only.** Existing content is never modified. A server
  whose name is already configured — or already imported earlier
  in the same run from another source — is skipped (first source
  wins). Importing twice changes nothing the second time.
- **Project-scoped.** Per-project servers from `~/.claude.json`
  are imported only when standing in their own project; in any
  other project they are reported as skipped, with the project
  they belong to named. Disabled servers are never imported.
- **Env values are classified per entry:**
  - A `${VAR}` reference in the source stays a reference,
    verbatim. It is never resolved or copied as a literal at
    import time. (At spawn time, the MCP client expands `${VAR}`
    from the process environment — new in this milestone; an
    unknown variable expands to empty.)
  - A value that *looks like a secret* is never copied. Signals:
    the key name (contains `TOKEN`, `SECRET`, `PASSWORD`,
    `PASSWD`, `API_KEY`, `APIKEY`, `AUTH`, `CREDENTIAL`,
    `PRIVATE`, `ACCESS_KEY`), or the value's shape (≥24 chars, no
    whitespace, ≥3 character classes, not a path or URL). The
    import writes `${KEY}` — a reference to a variable of the same
    name — and the report tells the user to set that variable.
    The literal stays only in the source config, where its owner
    put it.
  - A VS Code `${input:...}` prompt cannot be resolved by oah;
    it is imported as a `${KEY}` reference with a note, like a
    secret.
  - Plain literals (paths, URLs, simple words) are copied.
- **Reports never print env values** — `oah discover` shows env
  variable *names* only, and import notes name variables, never
  values.
- A malformed existing `./oah.toml` is a hard error: import
  refuses rather than appending to a file oah cannot parse.

## 3. Graph-recorded discoveries

Every discovery — an MCP server found or imported, a skill found,
an instruction file loaded — is upserted into the Agent Graph as
a node of type `discovery` (an oah extension beyond the Agent
Graph paper's Table 1, marked as such in `graph.rs`). The node id
is stable — `discovery:<kind>:<source>:<name>` — so re-discovery
updates the same node: `first_seen` is preserved, `last_seen`,
the session ref, and the `imported` flag update. Recording happens
in `oah discover` and at every run setup. It is best-effort: a
graph failure warns and never fails a run.

## 4. The lessons lifecycle

Lessons live in `lessons.jsonl` in the oah data dir (next to
sessions and `memory.jsonl`), with a companion observation log,
`check_failures.jsonl`. A lesson is
`{id, kind, key, text, evidence: [trace refs], origin, status,
created, last_confirmed}`.

**Memory hygiene.** Three rules keep the store honest as it
grows. (1) A lesson is a record of evidence, not an
instruction: candidates derive only from the hard signals
below, never from a run's task text — a one-off order is a
decision for that run, and only later confirmation earns a
standing rule. (2) Corrections land in place: new evidence for
the same (kind, key) carrying different text corrects a
*candidate*'s text on the same lesson, never a second
conflicting one; an established lesson's text is never
rewritten. (3) Provenance is kept: `origin` names the run mode
and task that produced the lesson, and `oah learn` shows it.
The `remember` tool carries the matching rule for memory
facts: a one-off task order is not a standing preference and
must not be stored as one.

**Capture is deterministic.** At run end, hard signals already in
the trace are extracted by rule — never summarised by a model:

| Kind | Signal | Lesson text |
|---|---|---|
| `check_fix` | a check span (or loop check) failed, then passed after a fix — in the same run, or fixed by a later run | names the check and its failure line |
| `critic_block` | a critic span with `VERDICT: BLOCK` | the task id and the block reason from the verdict line |
| `gate_denial` | a tool span carrying the registry's human-only denial | the blocked pattern and the attempted subject |
| `eval_failure` | the run's eval verdict failed (or an in-trace eval span says so) | the task id and the resolved/total counts |

**Promotion needs positive evidence from a later run.** A
candidate becomes `established` only when a *different, later*
trace confirms it:

- `check_fix`: the same check passes with no preceding failure
  in that run (a first-try pass). The pass that fixed the check
  never counts as its own confirmation.
- `critic_block`: a later run of the same task id whose critic
  returns `VERDICT: PASS`.
- `eval_failure`: a later eval of the same task id passes.
- `gate_denial`: **never promoted — candidate-only by design.**
  "The pattern was not attempted again" is the absence of
  evidence, not positive evidence, and no honest signal in a
  trace can confirm it. The lesson still records the blocked
  pattern for the user (see `oah learn --candidates`).

**Injection is conservative.** Only established lessons enter the
system prompt, in a `Lessons from past runs` section: at most 5,
most recently confirmed first, within a 1,600-character budget (a
lesson that does not fit is skipped whole, never cut
mid-sentence). Candidates are never injected. `oah learn` prints
established lessons with status and evidence; `oah learn
--candidates` includes candidates.

Capture runs at the end of `oah run` (with the eval verdict when
graded), at chat exit, per `oah loop` cycle, and after
`oah verify`. It is best-effort: a lessons-store failure warns
and never fails a run.

## 5. The `remember` tool

Before this milestone the agent could *recall* memory but not
write it — records were written only by the harness at run end.
The `remember` tool closes that: `remember {"fact": "…"}` appends
a record to the memory store (source `remember-tool`) and adds
the graph Memory node immediately, with a `derived-from` edge to
a stable provenance node `run:remember-tool` — an honestly
labelled anchor, since the tool is not itself a run — so paper
invariant 2 (every Memory is derived from a Run) holds for
remembered facts too.

The tool goes through the registry's human-only gate review like
every other tool, and is deliberately **not** human-only: its
gate subject is the tool name itself, never the fact text, so a
fact *about* a gated action ("never run git push without asking")
cannot trip the gate. A user who wants remembering gated can add
`remember` to the `human_only` list in `oah.toml`, like any tool.

## Honest limits

- **Orchestrate runs do not capture lessons yet.** The
  orchestrator path never used the run-recording path
  (`record_run_in_graph_and_memory`), and lesson capture is wired
  alongside it; orchestrate traces are written but not yet mined.
  Run/chat/loop/verify are covered.
- **Team-member (subagent) discoveries are not separately
  recorded.** Setup-level recording covers the session's
  configured servers, skills, and instructions; per-member
  provisioning records remain the teams feature's own files.
- **Discovery is a point-in-time scan.** There is no file
  watching: a config changed mid-session is picked up at the
  next run setup or the next `oah discover`.
- **HTTP headers beyond the bearer token are not carried.**
  oah's `[[mcp.servers]]` shape has no general headers field, so
  a source server that authenticates with a custom header (say
  `X-Api-Key`) is discovered and reported — with the header named
  in a warning — but connects without it and will likely fail
  auth at the server. Servers that use
  `Authorization: Bearer ${VAR}` are fully supported.
- **Lessons match on exact keys** (check name, task id, gate
  pattern). Two tasks with different ids never confirm each
  other's lessons, and a renamed check starts a new lesson —
  fuzzy matching was rejected as dishonest confirmation.
- **The secret heuristic is a heuristic.** It errs toward not
  copying (a false positive costs the user one env var to set),
  but a secret in an innocuously-named, short, or spaced value
  can still look like a plain literal. Review imported `env`
  blocks before committing `oah.toml`.
- **`${VAR}` expansion applies to stdio server env only**,
  matching where imported references land; HTTP bearer tokens
  already worked by env-var name (`bearer_env`).
