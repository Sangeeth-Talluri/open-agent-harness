# Artifacts, diagrams, stats

Three features that make runs inspectable after the fact:
every completed run leaves a human-openable **artifact
bundle**, the graphs render as **diagrams** (Mermaid or DOT),
and `oah stats` rolls the recorded data up into a **usage
report**. None of them add instrumentation — they read and
render what the harness already records (traces, the outcomes
ledger, the Agent Graph).

## Artifacts

When a run finishes — `oah run`, a chat session, a completed
`oah loop` cycle, a build inside `oah orchestrate`, a verify
run — the harness writes a bundle to the data dir:

```
<data dir>/oah/artifacts/<run-id>/
  report.html   one self-contained file: inline CSS, no
                external assets, openable in any browser
  report.md     the same content in Markdown, with the run
                graph embedded as a Mermaid block
  meta.json     the listing index (id, times, task, model,
                outcome, token/cost totals)
  *.mmd         diagrams the agent saved with the `diagram`
                tool during the run, copied in
```

The run id is the run's trace id. An orchestrated run's bundle
is regenerated at the end of the orchestration, so it carries
the review and scope evidence too, not just the build.

The report contains, when the run produced them:

- the task, and the run's identity (id, time, agent version,
  model, outcome chip);
- **model decisions** — every router/pin decision recorded in
  the trace, with its reason;
- the **result** text;
- the **step timeline** — spans flattened in start order:
  name, kind, status, elapsed, tokens;
- **files written or edited** (the write/edit tool calls);
- **checks** with pass/fail and details, extracted with the
  same deterministic rules the lessons loop uses;
- the **critic verdict**, and for orchestrations the
  **two-axis review** (Standards and Spec reported separately,
  never merged);
- the **surgical scope partition** — in-scope, incidental, and
  out-of-scope files;
- **tokens and cost** — cost reads `unknown` when the run's
  price was unknown, never $0;
- **lessons** the run produced or confirmed (from the lessons
  store, keyed by trace ref).

Two safety rules shape the implementation:

- **Run content is untrusted.** Everything a trace carries —
  task text, model output, tool results — is HTML-escaped in
  `report.html`. The file is safe to open and to share.
- **Generation never fails a run.** Artifact writing happens
  after the run's outcome is settled; an error is a warning on
  stderr (`[oah] warning: artifact generation failed: ...`),
  and a successful write prints `[oah] artifact: <dir>`.

Content is bounded so bundles stay small: at most 200 steps,
100 files, and fixed caps on the task/result text, each marked
with a truncation note when hit.

### Browsing bundles

```bash
oah artifacts                  # list, newest first
oah artifacts show <id>        # paths; the Markdown on stdout when piped
```

Ids can be abbreviated to a unique prefix. On a terminal the
list is a table with an outcome chip; piped, it is plain lines
(the UI contract: piped output never changes shape).

## Diagrams

### Agent Graph export

```bash
oah graph export                                  # whole graph, Mermaid
oah graph export --session <id>                   # one run's subgraph
oah graph export --format dot --out graph.dot     # Graphviz DOT
```

Mermaid output is a `flowchart TD`: one node per graph node,
labeled `type: label`, edges labeled with their type. Labels
are sanitized for Mermaid (quotes, brackets, and other syntax
characters neutralized; long labels capped), and exports are
capped at 300 nodes with a truncation comment — a diagram is
for reading, not a database dump. `--session` restricts the
export to a run node plus the nodes it touched (spans,
failures, checks, verdicts, and one hop out) and never crosses
into another run. GitHub renders the Mermaid output natively
in any Markdown file or issue.

### Map diagrams

`oah map show --mermaid` prints the plan map's usual tree and
appends the same map as a Mermaid flowchart: the destination,
tickets grouped by state (decided / frontier / blocked /
claimed / fog / out of scope), `depends_on` edges dashed.

### The `diagram` tool

Agents can save diagrams of their own — an architecture sketch
in a plan, a state machine in a design note:

```
diagram(title: "auth flow", mermaid: "flowchart TD\n  A[login] --> B{ok?}")
```

The tool sanity-checks the source (non-empty, within a size
cap, and the first line starts with a known Mermaid diagram
keyword — `flowchart`, `graph`, `sequenceDiagram`,
`classDiagram`, `stateDiagram`, `erDiagram`, `journey`,
`gantt`, `pie`, `mindmap`, `timeline`, `gitGraph`), then saves
it as a `.mmd` file in the data dir's `diagrams/` folder and
returns the path. When the run's artifact bundle is generated,
diagrams the run saved are copied into it. The tool is a write
tool: it goes through the registry and the human-only gate
like any other write.

## Stats

```bash
oah stats                # last 30 days
oah stats --days 7
```

Two existing sources, kept separate because they measure
different things:

- **Run counts and success rates** come from the outcomes
  ledger (`outcomes.jsonl`) — one record per finished run, so
  nothing is double-counted. The rate shown is the *strong*
  success rate (runs with a real evaluative signal: checks,
  eval, critic); a model with no strong outcomes shows `—`,
  not a made-up number.
- **Tokens and cost** come from the trace files, aggregated
  per (provider, model). A trace whose price was unknown adds
  its tokens and one to the *unknown-cost runs* count — the
  dollar column only ever sums known prices.

Output: totals for the window, a per-model table, and a
per-task-class table — a panel and tables on a terminal, plain
lines when piped. With nothing recorded in the window, the
command says so plainly and exits 0.
