# The oah CLI UI — design language

The CLI is the product's face. This document describes the
presentation layer in `src/ui.rs`: what the elements mean, when
they appear, and the contract that keeps scripts safe.

## The contract: plain when piped

Rich rendering is a **TTY-only dress over the same facts**:

- When stdout is not a TTY, every command prints exactly what
  it printed before the UI existed — plain, parseable, stable.
  Tests assert this (`tests/ui_cli.rs`: piped `doctor` and
  `skills list` contain no ANSI escapes).
- Live progress (the spinner, the step log) goes to **stderr
  only**, and only when stderr is a TTY. A run's stdout is the
  model's text and nothing else.
- No command changed its semantics, exit codes, or flags. The
  only additions are presentational: a global `--no-color`
  flag, `oah graph summary`, and `oah ui preview`.

### Opt-outs and fallbacks

| Signal | Effect |
|---|---|
| `NO_COLOR` (any value) | No ANSI color anywhere |
| `OAH_NO_COLOR` | Same, oah-specific |
| `--no-color` | Same, per invocation |
| `TERM=dumb` | No color, ASCII glyphs |
| `OAH_ASCII=1` | ASCII glyphs and box drawing (color stays) |
| Non-UTF-8 locale (`LANG`/`LC_ALL`) | ASCII glyphs |
| `OAH_WIDTH` / `COLUMNS` | Layout width override |

Width otherwise comes from the terminal itself
(`ioctl(TIOCGWINSZ)`, hand-rolled — the crate list gained no
dependencies for this milestone), falling back to 80 columns.

## Color semantics

Surfaces ask for a **role**, never a raw color:

- **Accent** (bold cyan) — the product's voice: panel borders,
  prompts, the current phase, the running spinner.
- **Success** (green) — passes, completed steps, SHIP.
- **Warn** (yellow) — hygiene findings, budget stops,
  candidate lessons, blocked gates that are not failures of
  the work itself.
- **Danger** (red) — failures, provider errors, BLOCK,
  out-of-scope changes, NOT SHIPPED.
- **Info** (blue) — neutral highlights.
- **Dim / Faint** — metadata: keys, paths, ids, elapsed
  times, hints. If it is not the point, it is dim.

Chips (` PASS `, ` FAIL `, ` ESTABLISHED `) are bold text on
the role's background in color, and degrade to `[PASS]`
brackets without it.

## Glyphs

One vocabulary everywhere, each with an ASCII fallback:
`✓ +` done · `✗ x` failed · `⚠ !` warning · `● *` current /
claimable · `○ o` pending / blocked · `◆ #` destination ·
`░ ~` fog · `⊘ 0` out of scope · `→ ->` leads to.
Trees draw with `├─ └─ │` (or `|- `- |` in ASCII).

## The elements

- **Panel** — a titled box (`╭─ title ─╮`). Used for the
  startup banner, run summaries, errors, lesson cards, axis
  reports, and verdicts. Borders take the semantic color of
  the content: accent for neutral, green/red for verdicts.
- **Rule** — a titled horizontal divider for sections.
- **Table** — ANSI-aware column alignment; the widest columns
  shrink to fit the terminal and cells truncate with `…`.
- **Key–value rows** — dim aligned keys, plain values.
- **Step log** — the live view of a run on stderr: each tool
  call is a line; a delegating `task` call indents everything
  beneath it; the running call animates on the spinner line
  and lands as a permanent line with glyph + elapsed when it
  finishes.
- **Progress bar** — counted work (`██████░░░░ 7/10`).
- **Humanizers** — `1.23k` tokens, `2m 05s` durations,
  `$0.0123` costs, and the honest word `unknown` when a price
  is not known. The UI never invents a number to look nicer.

## Surfaces

- `oah run` / `oah chat` — banner panel (model, session,
  tools, skills), the step log during the run, and a **run
  summary** panel at the end (stop chip, steps, tokens, cost,
  duration, spend). A provider error gets its own danger
  panel with the provider's detail. The chat prompt carries
  the model name in accent.
- `oah doctor` — one panel, one row per check, glyph per
  status.
- `oah skills list` — a table: skill, origin, invocation
  mode, description.
- `oah discover` — ruled sections per source with counts;
  hygiene findings are warning rows; import results are
  chips.
- `oah learn` — one card per lesson: status chip, kind,
  wrapped text, dim metadata, disposition.
- `oah verify` — check rows as chips, the surgical partition
  color-coded (in-scope green, incidental dim, out-of-scope
  red), and the final verdict as a panel.
- `oah orchestrate` — a phase timeline
  (`✓ plan ── ● build ── ○ test ── ○ review ── ○ ship`) at
  every phase header; the two review axes as separate panels,
  never merged; SHIP / NOT SHIPPED as a verdict panel.
  Swarm frontier waves print as grouped rows with per-worker
  glyphs and elapsed times.
- `oah agents` — roster and task board as tables.
- `oah sessions` — past chat sessions as a table: number,
  last-modified time, message count (a corrupt file shows a
  danger `?`, never a guessed number), first message,
  pending human decisions (count and kind, in warn color,
  until answered), errors, file name; a closing line counts
  the sessions waiting on a human decision. Piped, the same
  facts print as plain lines.
- `oah map show` — the wayfinder tree (below).
- `/grill` — rounds under a rule, questions numbered, the
  recommended answer chipped.

## Samples

Startup banner and a run (demo provider):

```
╭── oah · OpenAgentHarness v0.3.0 ───────────────────────────────╮
│ model    fake / fake-1                                        │
│ session  /home/user/.local/share/oa…/session-1796336194.jsonl │
│ tools    8 (1 external)                                       │
│ skills   0 discovered                                         │
╰───────────────────────────────────────────────────────────────╯
✓ bash echo orchestrator demo ok · 10ms
VERDICT: PASS — demo task complete.

╭── run summary ────────────────────────────────╮
│ stop       completed                         │
│ steps     3                                  │
│ tokens    150 in · 60 out                    │
│ cost      unknown                            │
│ duration  22ms                               │
│ spend     cost unknown spent / no budget set │
╰──────────────────────────────────────────────╯
```

(The ` completed ` stop value is a filled chip in color.)

`oah doctor`:

```
╭── oah doctor · v0.3.0 ─────────────────────────────────────────╮
│ config        ⚠ none found (using defaults)                    │
│ credentials   ⚠ /home/user/.config/oah/auth.json (not created) │
│ git           ✓ git version 2.43.0                             │
│ providers     1 of 18 with a credential source                 │
│ instructions  ⚠ none (no AGENTS.md, CLAUDE.md, or GEMINI.md…)  │
│ ecosystem     0 MCP server(s) in other tools' configs · 8 sk…  │
╰────────────────────────────────────────────────────────────────╯
```

`oah skills list`:

```
── skills · 8 discovered ─────────────────────────────────────────
skill                  │ origin           │ mode         │ description
────────────────────── │ ──────────────── │ ──────────── │ ───────────
coding-discipline      │ project (skills) │ model        │ Working d…
improve-codebase-arch… │ project (skills) │ user-invoked │ Scan a co…
```

`oah map show` — the wayfinder tree:

```
◆ map 'launch' — destination:
  ship the payments rework
├─ ✓ decisions so far (1) — generated from closed tickets
│  └─ which queue should jobs use?
│     → durable queue
├─ ● frontier (1 claimable)
│  └─ [task · HITL] pick the retry policy 2
├─ ○ blocked (1)
│  └─ wire the dead-letter alert — waiting on map:launch:ticket:2
├─ ░ fog (1) — too fuzzy to schedule, sharpen into tickets
│  └─ maybe a mobile app someday
└─ ⊘ out of scope (1) — never on the frontier
   └─ rewriting the billing UI
```

`oah verify` (excerpt):

```
✓ canary self-test: ok (the machinery correctly fails bad checks)
  [ pass ] tests — 347 passed
  [ FAIL ] lint — 2 findings
surgical scope ✓ 3 in-scope · 1 incidental · ✕ 1 out-of-scope
  out-of-scope: src/unrelated.rs
╭── verify ─╮
│ ✗ FAIL    │
╰───────────╯
```

(The `[ pass ]` chips are filled in color on a terminal.)

## Preview without running anything

`oah ui preview` prints one of each element — banner panel,
chips, table, tree, progress bar, summary panel, error
panel. It forces rich layout even when piped (it is a design
surface), while still honoring the color opt-outs and
`OAH_ASCII`.

## Known simplifications

- Width counts East-Asian wide runes as 2 and everything
  else as 1; combining marks count as 1, so heavily-accented
  text can be a column off inside boxes.
- The step log's spinner owns the last stderr line while a
  tool call runs; other stderr notices clear and redraw it.
  Interleavings from concurrent team agents on one terminal
  can still garble a frame — the permanent lines always land
  correctly.
