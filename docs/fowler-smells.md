# Fowler smell baseline — the Standards axis's shipped reference

The baseline the Standards review axis judges against when a
repo has no standards file of its own (and the floor under a
repo file that says less). The smell *catalogue* is Martin
Fowler's, from *Refactoring* (2nd ed., 2018) — the names and
the idea are his; the one-line glosses below are this project's
own wording. Repo standards override this baseline wherever
they speak; where they are silent, the baseline applies.

Smells are judgement calls, not crimes: a smell is a reason to
look, never by itself a reason to block. The Standards axis
must say *why* a smell matters in this diff, or not raise it.

- **Duplicated Code** — the same logic in more than one place
  in the change; a fix tomorrow must be made twice.
- **Long Function** — a function doing several jobs at once;
  the reader must hold all of them in mind together.
- **Long Parameter List** — so many parameters that callers
  cannot tell what a call means without reading the definition.
- **Divergent Change** — one module edited for several unrelated
  reasons across the change; its responsibilities are mixed.
- **Shotgun Surgery** — one logical change smeared across many
  files; the opposite smell of Divergent Change.
- **Feature Envy** — a function that reaches into another
  object's data more than its own; the behaviour sits in the
  wrong place.
- **Data Clumps** — the same few values travelling together
  through signatures without a type of their own.
- **Primitive Obsession** — domain concepts (money, ids, ranges)
  carried as raw strings/numbers, so invalid values type-check.
- **Repeated Switches** — the same type-switch duplicated in
  several places; a new case must be hunted down everywhere.
- **Speculative Generality** — abstraction, parameters, or
  hooks built for needs nobody has yet (this is also the
  Karpathy simplicity principle: no features beyond what was
  asked, no abstractions for single-use code).
- **Message Chains** — long `a.b().c().d()` navigation; the
  caller depends on every link's shape.
- **Middle Man** — a function or type that mostly forwards to
  something else and earns nothing for the indirection.
- **Refused Bequest** — an implementor that ignores or overrides
  most of what it inherits/specifies; the shared contract is a
  fiction.

Review rule: cite the smell by name, point at the lines, and
state the concrete cost in *this* change. "This is a Long
Function" with no cost stated is not a finding.
