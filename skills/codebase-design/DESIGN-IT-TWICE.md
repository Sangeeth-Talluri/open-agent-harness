# Design It Twice

Your first interface idea is rarely your best one. When a
deepening candidate deserves real exploration, run this
pattern: several sub-agents design the interface in parallel,
each under a different constraint, and the designs compete.

Uses the vocabulary of [SKILL.md](SKILL.md): **module**,
**interface**, **seam**, **adapter**, **leverage**.

## Process

### 1. Frame the problem space

Write a short explanation of the problem for the user before
any sub-agent starts:

- The constraints any candidate interface has to satisfy
- The dependencies involved, and which category each falls
  into (see [DEEPENING.md](DEEPENING.md))
- A rough sketch of code that makes the constraints concrete
  — illustrative only, explicitly not a proposal

Show it to the user, then move straight to Step 2; the user
can read and think while the sub-agents work.

### 2. Spawn sub-agents

Start 3 or more sub-agents in parallel, each in a fresh
context. Each one owes a **radically different** interface for
the same deepened module.

Brief each agent separately and technically: file paths,
coupling details, the dependency category from
[DEEPENING.md](DEEPENING.md), what will sit behind the seam.
This brief is a working document, distinct from the
user-facing framing in Step 1. Vary the design constraint per
agent:

- Agent 1: "Shrink the interface as far as it will go: 1–3
  entry points. Maximise the leverage of each."
- Agent 2: "Optimise for flexibility: many use cases, room to
  extend."
- Agent 3: "Optimise for the common caller: the default path
  should be trivial."
- Agent 4 (when relevant): "Design around ports & adapters
  for the cross-seam dependencies."

Put both vocabularies in every brief — the architecture terms
from [SKILL.md](SKILL.md) and the project's domain terms from
GLOSSARY.md — so all agents name things the same way.

Each sub-agent returns:

1. The interface: types, methods, parameters, and the
   invariants, ordering rules, and error modes that come with
   it
2. A usage example showing how callers would actually call it
3. What the implementation conceals behind the seam
4. The dependency strategy and its adapters (per
   [DEEPENING.md](DEEPENING.md))
5. Trade-offs: where the leverage is strong, where it is thin

### 3. Present and compare

Walk the user through the designs one at a time so each can
land, then compare them in prose along three measures:
**depth** (leverage at the interface), **locality** (where
change concentrates), and **seam placement**.

Finish with a recommendation, not a menu: name the design you
judge strongest and say why. If the best answer borrows pieces
from several designs, propose the hybrid and defend it.
