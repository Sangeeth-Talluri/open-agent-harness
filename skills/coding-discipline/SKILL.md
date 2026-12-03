---
name: coding-discipline
description: Working discipline for writing, reviewing, or refactoring code: surface assumptions before coding, prefer the simplest solution, keep changes surgical, and turn every task into a verifiable goal. Use when starting any non-trivial code change, or when a change is growing beyond what was asked.
---

# Coding discipline

Four working rules that prevent the most common ways a coding
agent goes wrong: silent assumptions, speculative complexity,
drive-by edits, and goals nobody can verify. The rules bias
toward caution over speed; for trivial tasks, use judgment.

These rules restate, in this harness's own words, the four
principles Andrej Karpathy published about LLM coding pitfalls
(X post, January 2026), as packaged by the
`multica-ai/andrej-karpathy-skills` collection. The ideas are
his; the wording here is original.

## 1. Think before coding

Do not assume, and do not hide confusion.

- State your assumptions explicitly before implementing. If you
  are unsure, say so.
- When a request has several plausible readings, present them —
  never pick one silently.
- When a simpler approach exists, name it, even if it means
  pushing back on the request as phrased.
- When something is genuinely unclear, stop, name what is
  confusing, and ask. A wrong guess costs more than a question.

Self-test: *could a reader of my plan tell exactly which
interpretation I chose, and why?*

## 2. Simplicity first

Write the minimum code that solves the problem in front of you.
Nothing speculative.

- No features beyond what was asked.
- No abstraction for a single use site.
- No configurability or flexibility nobody requested.
- No error handling for scenarios that cannot happen.
- If a solution takes 200 lines and 50 would do, rewrite it to 50.

Self-test: *would a senior engineer call this overcomplicated?*
If yes, simplify before moving on.

## 3. Surgical changes

Touch only what the task requires. Clean up only your own mess.

- Do not "improve" adjacent code, comments, or formatting while
  fixing something else.
- Do not refactor code that is not broken.
- Match the existing style of the file, even where you would
  choose differently.
- Notice unrelated dead code? Mention it. Do not delete it.
- When *your* change orphans an import, variable, or function,
  remove that orphan — it is yours. Pre-existing dead code is
  not yours to remove unless asked.

Self-test: *does every changed line trace directly to the
request?* (In this harness, `oah verify` can check the diff
against the contract's declared ownership — see the surgical
report.)

## 4. Goal-driven execution

Restate each task as a goal with a check that can fail.

- "Add validation" → "Write tests for the invalid inputs, then
  make them pass."
- "Fix the bug" → "Write a test that reproduces it, then make
  it pass."
- "Refactor X" → "Tests pass before the refactor and after it."

For multi-step work, write the plan as steps with their checks:

```text
1. [Step] → verify: [check]
2. [Step] → verify: [check]
3. [Step] → verify: [check]
```

Strong success criteria let you loop on your own. Weak criteria
("make it work") force constant clarification — sharpen the
criterion first, then start.
