# Human waits — steps blocked on a human action

Some steps fail for a reason that is not a bug: the command is
fine, but a human must do something outside the harness first.
The driving case is an interactive sign-in:

```
$ gcloud alloydb instances list --region us-central1
ERROR: (gcloud.alloydb.instances.list) There was a problem refreshing
your current auth tokens:
Reauthentication failed. cannot prompt during non-interactive execution.
Please run:

  $ gcloud auth login

to obtain new credentials.
```

Only the human can fix that — in their own terminal, with their
own credentials. Before this feature, the harness treated the
output as an ordinary tool error: the model saw a failure, might
retry the same command in a loop, invent workarounds, or the run
simply died — and even when the model politely asked the human
to sign in, nothing in the harness waited, remembered the
blocked step, or retried it afterwards.

Now a blocked step is a first-class state: **waiting for a
human**. The code lives in `src/humanwait.rs` (classifier,
records, model-facing texts), `src/agent.rs` (loop resolution),
`src/session.rs` (the wait events), and `src/main.rs` (the
terminal panel and the resume path).

## What gets detected

The classifier (`classify_human_block`) looks at failed `bash`
results only. It is deliberately conservative — three rule
families, all matched case-insensitively over the full output:

1. **Strong phrases** — sentences that only occur when a CLI is
   refusing to prompt or demanding reauthentication:
   `cannot prompt during non-interactive`, `reauthentication
   failed`, `reauthentication is required`, `requires
   interactive login`, `requires interactive authentication`,
   `user interaction is required`, `interaction_required`
   (Azure AD), `this command requires you to be logged in`
   (npm), and kin.
2. **A known login command in an instructional context** — one
   of `gcloud auth login`, `gcloud auth application-default
   login`, `aws sso login`, `az login`, `gh auth login`,
   `docker login`, `npm login` / `npm adduser`, `oc login`,
   `heroku login`, `firebase login`, `vault login`,
   `fly auth login`, `doctl auth init`, `supabase login`,
   `vercel login`, `netlify login` — named together with an
   instruction cue (`please run`, `run:`, `run this`,
   `in your terminal`, `you must run`, …). A login command
   mentioned without a cue does not fire: documentation text
   and test names mention these commands for other reasons.
3. **Expiry combos** — a token/session/credential that has
   `expired`, together with a human-directed remedy (`log in`,
   `sign in`, `browser`, `sso session`); an SSO session that
   has expired fires on its own. A bare "token expired" API
   error does **not** fire — a program can handle that itself.

The human's action is extracted from the output: a line that is
the login command (the usual `$ gcloud auth login` shape) wins,
then a login command named mid-sentence (`Please run 'aws sso
login --profile prod' to refresh` → `aws sso login --profile
prod`), then a generic instruction naming the blocked program.

What never classifies (pinned by negative tests): ordinary
nonzero exits, missing files, permission-denied paths, compile
errors, failing tests that mention "login" as a noun, git HTTPS
"Authentication failed", and any successful command. The
patterns live in one place (`STRONG_PHRASES`, `LOGIN_COMMANDS`,
`INSTRUCTION_CUES` in `src/humanwait.rs`) so they are easy to
extend — keep every addition this specific.

## Chat mode: the panel

In `oah chat`, when a step classifies, the harness itself —
not just the model — pauses the step and shows a panel:

```
╭─ waiting on you ───────────────────────────────────────╮
│ A step is blocked on something only you can do.        │
│                                                        │
│ Blocked command:                                       │
│   gcloud alloydb instances list --region us-central1   │
│                                                        │
│ Do this in your own terminal:                          │
│   gcloud auth login                                    │
│                                                        │
│ The harness will not run it for you, and it never      │
│ sees your password or tokens.                          │
╰────────────────────────────────────────────────────────╯
[oah] press Enter when done — or type 'skip' to continue
without it, 'abort' to end:
```

- **Enter / `done`** — the harness retries the *original*
  command once, through the normal tool path (gate, budgets,
  sandbox all apply), and the session continues with the real
  output. The model sees the output prefixed with a note that
  the human completed the step and the command was retried.
- **`skip`** — the step is marked skipped; the model is told
  the human chose to skip it (not an error, so it never counts
  toward the circuit breaker) and continues without it.
- **`abort`** — the run ends cleanly (stop: `stopped`).

While the panel is up, nothing spins and the failing command
is never re-run on its own. If a retry hits the same block
again, the panel is re-presented with the fresh output — up to
3 presentations per step (`MAX_WAIT_ATTEMPTS`). Past the cap
the run pauses as `waiting_human` (below) instead of asking
forever. EOF at the panel (stdin closed) counts as *abort*,
never as a faked "done".

Subagents spawned with the `task` tool inherit the panel (same
human, same turn). Team members do not — they run in the
background, so a member's blocked step pauses the member as
`waiting_human` where the lead can see it.

## Run mode: the `waiting_human` status

`oah run`, `oah loop`, and `oah orchestrate` have no human at
the terminal, so they never prompt and never hang. The run
ends with a distinct status — **`waiting_human`** — recorded
identically everywhere the run is recorded:

- the session file: a `human_wait` event (the block, including
  the exact tool input) and the stop reason `waiting_human`;
- the trace: status `waiting_human` and a `human_wait` entry
  in trace meta (command, instructions, reason, excerpt);
- the outcomes ledger: `stop_reason: "waiting_human"` plus
  `blocked_command` and `human_action` fields on the record. A
  paused run is *weak evidence* for routing — it counts as
  neither a success nor a failure;
- the artifact bundle: `meta.json` carries `status:
  "waiting_human"` with `blocked_command` / `human_action`,
  and the reports gain a "Waiting on a human" section.

`oah run` exits 2 (its generic "did not complete" code) and
prints the action and the resume command. In `oah loop`, a
paused cycle ends the loop with `LoopStop::WaitingHuman`
before the check runs — there is nothing to judge, and no
later cycle can pass the same wall. In orchestrate, the phase
stops as it would for any non-completion, with the stop named
`waiting_human` and the human action printed.

The tool result the model sees for the blocked step says
**PAUSED — waiting for a human**, names the action, and states
that the run has not failed and the step must not be retried or
worked around. That wording is the point: a failure invites
retries and workarounds; a pause does not.

## Resuming

A pending wait stays visible until it is answered: `oah
sessions` marks every session still waiting on a human
decision with its pending count and kind (e.g. `1 pending
(human_wait:bash)` — never the blocked command or its
instructions) and ends the list with how many sessions are
waiting, so a paused run is never buried in the list as
merely old or finished.

The wait state lives in the session file, so the existing
resume paths are the unpause paths:

```
oah sessions resume <n>          # or
oah chat --resume <session file>
oah run  --resume <session file> "continue the task"
```

At startup, before anything runs, a pending wait (the latest
`human_wait` event with no `human_wait_resolved` after it) is
surfaced:

```
[oah] this session is waiting on: gcloud auth login — press
Enter when done …
```

- **done** — the blocked step is retried verbatim (the exact
  recorded tool input, through the registry), a
  `[human wait resolved]` message carrying the real output is
  appended to the conversation, and the run continues.
- **skip** — the resolution is recorded and the model is told
  the step was skipped by the human.
- **abort** — the resolution is recorded and the session ends
  there, without running.

If there is no human to ask — `oah run --resume` with stdin
piped, for example — the resume prints the pending action and
exits 2, leaving the wait pending. It never hangs and never
pretends the human confirmed.

## Safety rules

- The harness **never runs the interactive login itself** and
  never asks for, sees, captures, or stores passwords or
  tokens. The human signs in, in their own terminal; the
  harness only waits and retries the original work command.
- The model is never told to ask the user for credentials —
  the PAUSED / SKIPPED texts say the opposite.
- The retry is the original command through the ordinary tool
  path: the human-only gate, write scope, sandbox, and result
  budgets all still apply to it.
- A wait is recorded *before* the panel is shown (session
  event first), so even a process killed at the panel leaves
  an honest pending wait, not a mysterious stop.

## Telemetry

The wait is a lifecycle event: `human_wait` spans land in the
trace (and can be hooked via `[[hooks]]`, like the other ten
events), next to the trace-meta record the outcomes ledger and
artifact bundles are derived from. The Agent Graph receives
exactly what it receives for any run — the standard
run/verdict extraction — and no new node types or edges were
added for waits: in particular the extractor does not invent a
justifying check for the `waiting_human` verdict, for the same
reason it never invents one for a `completed` verdict.

## Honest limits

- **Detection is pattern-based.** It covers the common
  cloud/CLI sign-in walls (gcloud, AWS SSO, Azure, GitHub CLI,
  Docker, npm, and the generic reauthentication phrasings).
  A CLI with a novel wording will be missed until its phrase
  is added to the tables; a false negative degrades to the old
  behaviour (an ordinary tool error), never to a wrong pause
  of unrelated work — the negative tests guard the other side.
- **A CLI that hangs waiting for input is a different
  failure.** The bash tool inherits the harness's stdin today,
  so a prompting CLI can sit reading input (or consuming
  input meant for the chat REPL) until the bash timeout stops
  it. Well-behaved CLIs — gcloud is one — detect a non-TTY
  stdin themselves and refuse, and that refusal is exactly
  what the classifier catches. A timeout is *not* classified
  as a human wait: a hang has many causes, and guessing
  "human" would mislabel real failures. (Feeding the bash
  tool a null stdin instead of the inherited one would make
  prompting CLIs fail fast with EOF; it is a deliberate
  follow-up, not part of this change, because it alters the
  tool's contract for every command.)
- **The retry assumes the human's action is the whole fix.**
  If the sign-in succeeds but the command fails differently,
  the new failure is an ordinary tool result — the loop treats
  it normally from there.
- **One wait at a time per step.** If a step issues several
  tool calls and more than one is human-blocked, the first
  engages the wait machinery; the rest of the step's calls
  complete as issued, and any later blocked step waits on its
  own turn.
