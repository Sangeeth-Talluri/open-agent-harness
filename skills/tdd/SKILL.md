---
name: tdd
description: Test-driven development. Use when the user wants to build features or fix bugs test-first, mentions "red-green-refactor", or wants integration tests.
---

# Test-Driven Development

TDD is the red → green loop. This skill is the reference that
keeps the loop producing tests worth keeping: what makes a
test good, where tests belong, the anti-patterns that hollow
them out, and the rules of the loop itself. Every section
applies on every cycle — consult them before and during the
loop, not after it.

When exploring the codebase, read `GLOSSARY.md` (if it
exists) so test names and interface vocabulary speak the
project's domain language, and respect ADRs in the area you
are touching.

## What a good test is

A test verifies behaviour through a public interface, never
implementation detail. The code underneath can be rewritten
wholesale and the test should not care. Read aloud, a good
test sounds like a specification — "user can checkout with
valid cart" names a capability — and it survives refactors
precisely because it never reached inside.

See [tests.md](tests.md) for examples and
[mocking.md](mocking.md) for mocking guidelines.

## Seams: where tests go

A **seam** is a public boundary where behaviour can be
observed without reaching inside. Tests live at seams, and
nowhere else.

**Test only at pre-agreed seams.** Before writing a single
test, list the seams under test and confirm them with the
user. No test gets written at an unconfirmed seam. Coverage
is always a choice — you cannot test everything — and
agreeing the seams up front is how the effort lands on
critical paths and complex logic instead of scattering across
edge cases.

Ask: "What's the public interface, and which seams should we
test?" Attach a one-line note to each proposed seam: what it
catches, what it misses.

When the interface itself is the open question — how deep the
module should be, where its seam belongs, what it should
expose — load the "codebase-design" skill for the vocabulary.
It is the shared source of the module, interface, depth,
seam, adapter, leverage, and locality terms: a reference to
consult, not a session to run.

## Anti-patterns

- **Implementation-coupled**: the test mocks internal
  collaborators, calls private methods, or verifies through a
  side channel (querying the database instead of using the
  interface). The tell: a refactor breaks it while behaviour
  stands still.
- **Tautological**: the assertion recomputes its expected
  value the same way the code computes it — `expect(add(a,
  b)).toBe(a + b)`, a snapshot derived by hand along the same
  path, a constant asserted equal to itself — so it passes by
  construction and can never disagree with the code. Expected
  values must come from an independent source of truth: a
  known-good literal, a worked example, the spec. (In this
  harness's terms, a tautological test is the test-level
  vacuous pass: green reported, nothing checked.)
- **Horizontal slicing**: all the tests first, then all the
  implementation. Tests written in bulk verify *imagined*
  behaviour — they pin the *shape* of things rather than
  user-facing behaviour, go insensitive to real change, and
  lock in a test structure before the implementation has
  taught you anything. Work in **vertical slices** instead:
  one test → one implementation → repeat, each test a
  **tracer bullet** informed by what the last cycle showed.

## Rules of the loop

- **Red before green.** The failing test comes first; then
  write only enough code to pass it. Do not anticipate future
  tests or bolt on speculative features.
- **One slice at a time.** One seam, one test, one minimal
  implementation per cycle.
- **Refactoring is not part of the loop.** It belongs to the
  review stage, outside the red → green implementation cycle.
