---
name: codebase-design
description: Shared vocabulary for designing deep modules. Use when designing or improving a module's interface, finding deepening opportunities, deciding where a seam goes, making code more testable or AI-navigable, or when another skill needs the deep-module vocabulary.
---

# Codebase Design

Good design hides a large amount of behaviour behind a small,
well-placed interface. This skill fixes the words for talking
about that — and insists everyone use the same ones — because
design conversations fall apart when each person reaches for a
different noun. The payoff for getting it right: callers gain
leverage, maintainers gain locality, and tests gain a surface
they can hold on to.

## The vocabulary

Use these terms as defined here. Do not swap in "component",
"service", "API", or "boundary" — loose synonyms are how the
shared language dies.

**Module** — anything that pairs an interface with an
implementation, at any scale: a function, a class, a package,
a slice that spans tiers. The word is deliberately silent
about size. _Avoid_: unit, component, service.

**Interface** — the complete set of facts a caller has to know
to use a module correctly. The signature is only the start:
invariants, ordering requirements, error behaviour, required
configuration, and performance characteristics all count.
_Avoid_: API, signature (both describe only the type-level
surface).

**Implementation** — the code inside the module. Keep it
distinct from **adapter**: a module can pair a thin adapter
with a heavy implementation (a database-backed repository) or
a heavy adapter with a thin implementation (an in-memory
stand-in). Say "adapter" when the conversation is about the
seam; "implementation" the rest of the time.

**Depth** — how much behaviour a caller can reach per unit of
interface they must learn. A module is **deep** when a small
interface unlocks a lot of behaviour, and **shallow** when the
interface is nearly as complicated as what sits behind it.

**Seam** — the place where behaviour can be changed without
editing at that spot; in practice, the location where a
module's interface sits. Choosing where a seam goes is a
design decision of its own, separate from choosing what hides
behind it. _Avoid_: boundary (already overloaded by
domain-driven design's bounded context).

**Adapter** — a concrete occupant of a seam: something that
satisfies an interface at that location. The word names a
role — the slot being filled — not the substance inside.

**Leverage** — the caller's dividend from depth: capability
bought per unit of interface learned, repaid at every call
site and in every test.

**Locality** — the maintainer's dividend from depth: when
something changes or breaks, the work and the knowledge stay
in one place instead of smearing across callers. Fix it once
and it is fixed everywhere.

## Deep and shallow, drawn

A **deep** module — narrow interface, substantial
implementation:

```
┌─────────────────────┐
│   Small Interface   │  ← Few methods, simple params
├─────────────────────┤
│                     │
│  Deep Implementation│  ← Complex logic hidden
│                     │
└─────────────────────┘
```

A **shallow** module — wide interface, thin implementation
(the shape to avoid):

```
┌─────────────────────────────────┐
│       Large Interface           │  ← Many methods, complex params
├─────────────────────────────────┤
│  Thin Implementation            │  ← Just passes through
└─────────────────────────────────┘
```

While shaping an interface, keep asking:

- Could there be fewer methods?
- Could the parameters be simpler?
- Could more of the complexity move inside?

## Principles

- **Depth lives in the interface, not the implementation.**
  Behind its seam a deep module may be assembled from small,
  swappable, mockable pieces; those pieces simply are not part
  of what callers see. A module may keep **internal seams** —
  private joints used by its own tests — alongside the one
  **external seam** at its interface.
- **The deletion test.** Picture removing the module. If the
  complexity disappears with it, the module was only passing
  work through. If the complexity resurfaces, duplicated, in
  caller after caller, the module was paying its way.
- **The interface is the test surface.** Callers and tests
  enter through the same door. Wanting to test past the
  interface is a smell that the module is the wrong shape.
- **One adapter means a hypothetical seam. Two adapters means
  a real one.** Do not cut a seam until something genuinely
  varies across it.

## Designing for testability

Interfaces that are easy to test tend to share three habits:

1. **Take dependencies as arguments instead of constructing
   them.**

   ```typescript
   // Testable: the gateway arrives from outside
   function settleInvoice(invoice, gateway) {}

   // Hard to test: the gateway is built inside
   function settleInvoice(invoice) {
     const gateway = new CardGateway();
   }
   ```

2. **Compute and return results rather than mutating through
   side effects.**

   ```typescript
   // Testable
   function shippingQuote(cart): Quote {}

   // Hard to test
   function applyShipping(cart): void {
     cart.total += fee;
   }
   ```

3. **Keep the surface small.** Fewer methods means fewer tests
   to write; fewer parameters means simpler test setup.

## How the terms relate

- Every **module** presents exactly one **interface** to its
  callers and its tests.
- **Depth** is a property of a **module**, judged against its
  **interface**.
- A **seam** is where a module's **interface** is located.
- An **adapter** occupies a **seam** and satisfies the
  **interface** there.
- **Depth** yields **leverage** for callers and **locality**
  for maintainers.

## Framings this vocabulary rejects

- **Depth as a ratio of implementation lines to interface
  lines**: it rewards bloating the implementation. Depth here
  means leverage, nothing else.
- **"Interface" as a language keyword or a class's public
  methods**: too narrow — the term covers every fact a caller
  must know.
- **"Boundary"**: the word already carries a domain-modeling
  meaning. Say **seam** or **interface**.

## Going deeper

- **Deepening a cluster, given its dependencies** — see
  [DEEPENING.md](DEEPENING.md): how to classify dependencies,
  hold seam discipline, and replace old tests rather than
  layering new ones over them.
- **Exploring alternative interfaces** — see
  [DESIGN-IT-TWICE.md](DESIGN-IT-TWICE.md): run several
  sub-agents in parallel under different design constraints,
  then compare what they produce on depth, locality, and seam
  placement.
