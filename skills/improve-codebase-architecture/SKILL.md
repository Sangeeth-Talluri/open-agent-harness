---
name: improve-codebase-architecture
description: Scan a codebase for deepening opportunities, present them as a visual HTML report, then grill through whichever one you pick.
disable-model-invocation: true
---

# Improve Codebase Architecture

Hunt down architectural friction and propose **deepening
opportunities**: refactors that convert shallow modules into
deep ones, in the service of testability and
AI-navigability.

This skill is user-invoked (`disable-model-invocation`): it
stays out of the model's listing and loads when the user asks
for an architecture review.

Two vocabularies govern everything below:

- Load the "codebase-design" skill for the architecture terms
  — **module**, **interface**, **depth**, **seam**,
  **adapter**, **leverage**, **locality** — and its principles
  (the deletion test, "the interface is the test surface",
  "one adapter = hypothetical seam, two = real"). Use those
  terms exactly in every suggestion; do not drift into
  "component," "service," "API," or "boundary."
- The project's domain language lives in `GLOSSARY.md`, and
  its settled decisions live in ADRs under `docs/adr/` — this
  process does not re-litigate them. Domain names point at
  good seams.

## Process

### 1. Explore

**Decide where to look before looking: YAGNI.** A deepening
only pays back by easing future changes, so weight the scan
toward the parts of the codebase that change most:

- If the user points at a direction — a module, a subsystem,
  a pain point — go there and skip the inference.
- Otherwise, walk a good stretch of commit history
  (`git log --oneline`) and find the hot spots: the files and
  areas that keep recurring. Let those paths draw your
  attention first. If churn is spread evenly with no hot spot,
  widen the net.

Read the domain glossary (`GLOSSARY.md`) and any ADRs in the
area before exploring.

Then send a sub-agent with a fresh context to walk the
codebase. Explore organically rather than by rigid heuristic,
and note where friction shows up:

- Where does grasping one concept mean bouncing between many
  small modules?
- Where are modules **shallow** — an interface nearly as
  complex as the implementation behind it?
- Where have pure functions been pulled out for testability
  while the real bugs live in how they are called (no
  **locality**)?
- Where do tightly-coupled modules leak across their seams?
- Which areas are untested, or resist testing through their
  current interface?

Run the **deletion test** on anything you suspect is shallow:
would deleting it concentrate complexity, or merely relocate
it? "Concentrates" is the signal worth chasing.

### 2. Present candidates as an HTML report

Render the findings as one self-contained HTML file in the OS
temp directory, so nothing lands in the repo. Resolve the
temp dir from `$TMPDIR`, falling back to `/tmp` (or `%TEMP%`
on Windows), and write
`<tmpdir>/architecture-review-<timestamp>.html` — a fresh
file per run. Open it for the user (`xdg-open <path>` on
Linux, `open <path>` on macOS, `start <path>` on Windows) and
give them the absolute path.

The report leans on **Tailwind via CDN** for layout and
**Mermaid via CDN** for diagrams where structure is
graph-shaped. Blend Mermaid with hand-built CSS/SVG visuals:
Mermaid for relationships (call graphs, dependencies,
sequences); hand-built markup for editorial visuals (mass
diagrams, cross-sections, collapse animations). Every
candidate gets a **before/after visualisation**. Be visual.

Each candidate renders as a card carrying:

- **Files**: the files and modules involved
- **Problem**: the friction the current shape causes
- **Solution**: in plain English, what would change
- **Benefits**: phrased as locality and leverage, including
  how testing improves
- **Before / After diagram**: side by side, custom-drawn,
  showing the shallowness and the deepening
- **Recommendation strength**: `Strong`, `Worth exploring`,
  or `Speculative`, shown as a badge

Close the report with a **Top recommendation** section: the
candidate you would tackle first, and why.

**Name things with the project's words and the discipline's
words.** Domain terms come from `GLOSSARY.md` and architecture
terms from `codebase-design`. If the glossary defines "Order",
write "the Order intake module" — not "the FooBarHandler",
and not "the Order service."

**ADR conflicts**: when a candidate contradicts an ADR,
surface it only if the friction is serious enough to justify
reopening the decision, and mark it plainly on the card (a
warning callout: _"contradicts ADR-0007, but worth reopening
because…"_). Do not pad the report with every theoretical
refactor an ADR happens to forbid.

[HTML-REPORT.md](HTML-REPORT.md) carries the full HTML
scaffold, diagram patterns, and styling guidance.

Do NOT propose interfaces yet. Once the file is written, ask
the user: "Which of these would you like to explore?"

### 3. Grilling loop

When the user picks a candidate, work its decision tree with
them (in `oah chat`, `/grill` runs this protocol):
constraints, dependencies, the shape of the deepened module,
what sits behind the seam, which tests survive.

Decisions crystallise into side effects as you go; load the
"domain-modeling" skill to keep the domain model current:

- **Naming a deepened module after a concept missing from
  `GLOSSARY.md`?** Add the term. Create the file lazily if it
  does not exist.
- **Sharpening a fuzzy term mid-conversation?** Update
  `GLOSSARY.md` on the spot.
- **The user rejects the candidate for a load-bearing
  reason?** Offer an ADR, framed as: _"Want me to record this
  as an ADR so future architecture reviews don't re-suggest
  it?"_ Offer only when a future explorer would need the
  reason to avoid re-suggesting the same thing; skip
  ephemeral reasons ("not worth it right now") and
  self-evident ones.
- **Want alternative interfaces for the deepened module?**
  Load "codebase-design" and run its design-it-twice parallel
  sub-agent pattern.
