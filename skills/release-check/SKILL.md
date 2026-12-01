---
name: release-check
description: Verifies a completed change against its acceptance cases before handoff or after a repair. Runs the harness's own honest checks, exercises the changed runtime behaviour, and reports passed, failed, and untested checks separately — an unrun check is never described as passed.
---

# release-check

Verifies a completed change against its acceptance cases before
handoff or after a repair. This is the harness adaptation of the
release-check skill from the orchestrator prompt
(`claude-agent-team/plans/orchestrator-prompt-claude-code.md`,
part 5). Same discipline, harness-specific commands: checks come
from `oah.toml`, runtime behaviour is exercised by running the
built `oah` binary, and "untested" has the precise meaning defined
in step 6.

## Steps

1. **Read the task, acceptance cases, and changed files.**
   Read the build contract (result, inputs, constraints, ownership,
   proof) and the diff. Know what the change claims to do and what
   would prove it before running anything.

2. **Run the checks configured in `oah.toml` `[[checks]]` via
   `oah verify`.** Record the exact command and outcome of every
   check. Do not substitute a different command for a configured
   one, and do not skip a configured check because it looks slow:
   a skipped check is *untested* (step 6), not passed.
   Run `oah verify --revert-test` as well when the change is a
   behaviour change with checks that should catch it: the checks
   must fail with the change reverted, or they are not evidence
   for the change.

3. **Exercise changed runtime behaviour. Run the built binary.**
   Build it (`cargo build` — dev build for iteration) and drive
   the real flow the change touches: `oah run` with the fake
   provider script for loop behaviour, `oah verify` for check
   behaviour, `oah run --eval` for eval behaviour. Check
   boundaries, errors, and persisted state where relevant
   (exit codes, trace files written, session files, eval verdicts).
   A green test suite alone never proves runtime behaviour.

4. **Review code and test diffs for regressions, weakened
   assertions, accidental edits, and unexplained dependencies.**
   Check that no test was weakened to make the change pass, that
   no unrelated file was touched, and that every new dependency
   (there should be none in this slice) is justified.

5. **Return each failure with reproduction steps and an owner.**
   After repair, repeat the affected checks — not just the one
   that failed, and never only the step that was edited.

6. **Report passed, failed, and untested checks separately. Never
   describe an unrun check as passed.**

## What "untested" means (precise)

A configured check is **untested** when it produced no evidence
either way:

- (a) it was **not executed** — e.g. its command could not be
  started at all (`oah verify` reports exit code -1, "failed to
  run check", as when the command's binary is missing); or
- (b) it **exited 0 while reporting 0 items checked** — a vacuous
  pass. It "passed" without checking anything, so there is no
  evidence it verified anything. (`oah verify` already fails the
  run on a vacuous pass; the release-check report additionally
  classifies it as *untested* rather than *failed*, to distinguish
  "no evidence" from "evidence of failure".)

A check that **exits non-zero is failed, even if it checked 0
items** — a non-zero exit is evidence of failure, not absence of
evidence. A check that exits 0 having checked at least its
configured `min_checked` items is **passed**.

## Report format

```text
release-check: <PASS | FAIL>
passed:
  - <check name> — <evidence, e.g. "12 items checked">
failed:
  - <check name> — <reason + reproduction steps + owner>
untested:
  - <check name> — <why no evidence: not executed / 0 items checked>
```

When there are no untested checks, print `untested: (none)` rather
than omitting the section — the reader must be able to tell the
difference between "nothing untested" and "untested not reported".
The same applies to `failed: (none)`.
