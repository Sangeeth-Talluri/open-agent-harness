---
name: diagnosing-bugs
description: Diagnosis loop for hard bugs and performance regressions. Use when the user says "diagnose" or "debug this", or reports something broken, throwing, failing, or slow.
---

# Diagnosing Bugs

A phased discipline for bugs that resist a first look. Work
the phases in order; skip one only when you can say out loud
why it does not apply.

In this harness, `oah diagnose "<symptom>" --check "<command>"`
mechanizes the Phase 1 gate: the run refuses to start until
the check goes red.

Before exploring, skim `GLOSSARY.md` (when the repo has one)
so your picture of the modules uses the project's own terms,
and check any ADRs covering the area you are about to touch.

## Redact first

This process surfaces commands, outputs, and captured
artifacts. **Scrub secrets before any of it is shown**: put
`<REDACTED>` where a credential was. Build loops that read
credentials from environment variables, so the secret stays in
the environment and out of the transcript. Captured traffic
carries auth headers — quote only the lines that carry signal.

If redaction leaves too little to diagnose from, say that and
ask the user rather than guessing.

## Phase 1: Build a feedback loop

**This phase is the whole game.** Given a tight pass/fail
signal that goes red on *this* bug, the cause will surface —
bisection, hypothesis testing, and instrumentation are all
just ways of spending that signal. Without one, staring at
the code is theatre. Invest disproportionate effort here, and
do not move on early.

### Ways to construct one, roughly in this order

1. **A failing test** at whichever seam reaches the bug:
   unit, integration, or end-to-end.
2. **An HTTP script** (curl or equivalent) against a running
   dev server.
3. **A CLI run** over a fixture input, with stdout diffed
   against a known-good snapshot.
4. **A headless browser script** (Playwright / Puppeteer)
   driving the UI and asserting on DOM, console, or network.
5. **A replayed trace.** Persist a real request, payload, or
   event log to disk and replay it through the code path in
   isolation.
6. **A throwaway harness.** Stand up the smallest subset of
   the system — one service, mocked dependencies — that
   exercises the buggy path with a single function call.
7. **A property / fuzz loop.** When the bug is "sometimes the
   output is wrong", fire a thousand random inputs at it and
   study the failure shape.
8. **A bisection harness.** When the bug arrived between two
   known states (commits, datasets, versions), automate "boot
   at state X, run the check" so `git bisect run` can drive
   it.
9. **A differential loop.** Push the same input through the
   old and new versions (or two configurations) and diff what
   comes out.
10. **A human-in-the-loop script.** Last resort: when only a
    person can click, script their part with
    `scripts/hitl-loop.template.sh` so the loop stays
    structured and its output flows back to you.

With the right loop in place, the bug is most of the way
fixed already.

### Tighten the loop

Treat the loop as a product and keep improving it once a first
version exists:

- Faster? Cache setup, skip unrelated initialisation, narrow
  the scope of what runs.
- Sharper? Assert on the exact symptom instead of "did not
  crash".
- Steadier? Pin the clock, seed the randomness, isolate the
  filesystem, freeze the network.

A flaky 30-second loop is barely better than none. A
deterministic 2-second loop is a superpower.

### Non-deterministic bugs

The target is not a perfect repro; it is a **higher
reproduction rate**. Run the trigger a hundred times, run it
in parallel, add load, squeeze timing windows, insert sleeps.
A bug that fires half the time is debuggable. One that fires
one time in a hundred is not — keep raising the rate until it
is.

### When no loop can be built

Stop and say so plainly. List what you tried. Then ask the
user for one of: (a) access to an environment where the bug
reproduces, (b) a redacted captured artifact — an HAR file, a
log dump, a core dump, a screen recording with timestamps —
or (c) permission to add temporary instrumentation in
production. Do **not** drift into hypothesizing without a
loop.

### Completion criterion: a tight loop that goes red

Phase 1 is done when the loop is **tight** and
**red-capable**: you can name **one command** — a script path,
a test invocation, a curl — that you have **already run at
least once** (show the invocation and its redacted output),
and that is:

- [ ] **Red-capable**: it drives the real bug code path and
  asserts the **user's exact symptom**, so it goes red while
  this bug lives and green once the bug is fixed. "Runs
  without erroring" does not count; the loop must be able to
  *catch this specific bug*.
- [ ] **Deterministic**: the same verdict on every run (for
  flaky bugs, a pinned, high reproduction rate, per above).
- [ ] **Fast**: seconds, not minutes.
- [ ] **Agent-runnable**: it runs unattended; a human takes
  part only through `scripts/hitl-loop.template.sh`.

If you notice yourself reading code to build a theory before
this command exists, **stop — reaching for a hypothesis first
is the exact failure this skill exists to prevent.** No
red-capable command, no Phase 2.

## Phase 2: Reproduce + minimise

Run the loop and watch it fail the way the user described.

Confirm:

- [ ] The failure the loop produces is the one the **user**
  reported — not a different, nearby failure. Wrong bug,
  wrong fix.
- [ ] It reproduces across repeated runs (or, for
  non-deterministic bugs, at a rate high enough to debug
  against).
- [ ] The exact symptom — message, wrong output, timing — is
  captured, so later phases can prove the fix addresses it.

### Minimise

With the loop red, cut the scenario down to the **smallest
version that still goes red**. Remove inputs, callers,
configuration, data, and steps **one at a time**, re-running
the loop after every cut, and keep only what the failure
cannot live without.

Two payoffs: the hypothesis space in Phase 3 shrinks with the
scenario, and the minimal case becomes the clean regression
test in Phase 5.

You are done when **every remaining element is load-bearing**:
taking any one of them away turns the loop green. Do not
proceed until the bug is reproduced **and** minimised.

## Phase 3: Hypothesise

Write down **3–5 ranked hypotheses** before testing any of
them; committing to the first plausible idea anchors
everything that follows.

Each hypothesis must be **falsifiable** — it must make a
prediction:

> Shape: "If <X> is the cause, then <changing Y> will make
> the bug disappear / <changing Z> will make it worse."

A hypothesis with no prediction is a vibe. Sharpen it or drop
it.

**Show the ranked list to the user before testing.** They
often re-rank it on the spot from knowledge you do not have
("we just shipped a change to #3"), or can strike hypotheses
they have already ruled out. It is a cheap checkpoint with an
outsized return. If the user is away, do not block: proceed
on your own ranking.

## Phase 4: Instrument

Every probe must answer to a prediction from Phase 3.
**Change one variable at a time.**

Choose instruments in this order:

1. **A debugger or REPL**, where the environment allows one.
   A single breakpoint outearns ten log lines.
2. **Targeted logs** at the boundaries that separate one
   hypothesis from another.
3. Never "log everything and grep".

**Tag every debug log** with a unique prefix, e.g.
`[DEBUG-a4f2]`, so cleanup later is one grep. Untagged
instrumentation lingers; tagged instrumentation is removed.

**Performance branch.** For perf regressions, logs are
usually the wrong instrument. Take a baseline measurement
first — a timing harness, a profiler, a query plan — then
bisect against it. Measure first, fix second.

## Phase 5: Fix + regression test

Write the regression test **before the fix** — but only where
a **correct seam** exists for it.

A seam is correct when a test there exercises the **real bug
pattern** as it occurs at the call site. A seam that is too
shallow — a single-caller test for a bug that needs several
callers, a unit test that cannot reproduce the triggering
chain — produces false confidence instead of protection.

**If no correct seam exists, that is itself the finding.**
Record it: the architecture is preventing this bug from being
locked down, and that belongs in the next phase's report.

When a correct seam does exist:

1. Convert the minimised repro into a failing test at that
   seam.
2. Watch it fail. If you forced the failure by mutating code
   or a fixture, `diff` against a pristine copy to prove the
   mutation is real before trusting the red.
3. Apply the fix.
4. Watch the test pass.
5. Re-run the Phase 1 loop against the original,
   un-minimised scenario.

## Phase 6: Cleanup

All of these, before declaring done:

- [ ] The original repro no longer reproduces (the Phase 1
  loop is green on it)
- [ ] The regression test passes — or the absence of a
  correct seam is documented
- [ ] Every `[DEBUG-...]` line is gone (`grep` the prefix to
  prove it)
- [ ] Throwaway prototypes are deleted, or moved somewhere
  clearly marked as debug material
- [ ] The hypothesis that turned out to be right is stated in
  the commit / PR message, so the next debugger inherits it
