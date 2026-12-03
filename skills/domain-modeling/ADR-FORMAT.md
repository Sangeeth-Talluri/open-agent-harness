# ADR Format

ADRs live in `docs/adr/`, numbered in sequence:
`0001-slug.md`, `0002-slug.md`, and so on.

Create the `docs/adr/` directory lazily — only when the first
ADR is written.

## Template

```md
# {Short title of the decision}

{1-3 sentences: what's the context, what did we decide, and why.}
```

That is the whole template. A single paragraph is a complete
ADR. The value is the record — *that* a decision was made,
and *why* — not a filled-out form.

## Optional sections

Add these only when they carry real weight; most ADRs need
neither.

- **Considered Options** — when the rejected alternatives are
  worth remembering.
- **Consequences** — when downstream effects are non-obvious
  enough to need calling out.

## When a decision changes

Code states *what* the system does and remains the source of
truth for it; an ADR supplies the *why*. When the code moves
past an ADR, write a new ADR for the new decision, name the
old approach in its Considered Options ("we did this, and
dropped it, because…"), and delete the old ADR — version
control keeps it. Apply the same deletion to any ADR that no
longer clears the bar below.

## Numbering

Look in `docs/adr/` for the highest number already used and
add one.

## When to offer an ADR

All three conditions must hold:

1. **Hard to reverse** — changing your mind later costs
   something real.
2. **Surprising without context** — a future reader will look
   at the code and wonder "why on earth did they do it this
   way?"
3. **A real trade-off** — genuine alternatives existed, and
   one was picked for specific reasons.

An easy-to-reverse decision needs no record: you will simply
reverse it. An unsurprising one will never make anybody
wonder. And with no real alternative, there is nothing to
record beyond "we did the obvious thing."

### What qualifies

- **Architectural shape.** "We're using a monorepo." "The
  write model is event-sourced; the read model is projected
  into Postgres."
- **Integration patterns between contexts.** "Ordering and
  Billing communicate via domain events, not synchronous
  HTTP."
- **Technology choices that carry lock-in.** Database,
  message bus, auth provider, deployment target — the choices
  that would take a quarter to swap out, not every library.
- **Boundary and scope decisions.** "Customer data is owned
  by the Customer context; other contexts reference it by ID
  only." The explicit no-s carry as much value as the yes-s.
- **Deliberate deviations from the obvious path.** "We're
  using manual SQL instead of an ORM because X." Anything a
  reasonable reader would assume the opposite of. These stop
  the next engineer from "fixing" something that was
  deliberate.
- **Constraints not visible in the code.** "We can't use AWS
  because of compliance requirements." "Response times must
  be under 200ms because of the partner API contract."
- **Rejected alternatives whose rejection is non-obvious.**
  If GraphQL lost to REST for subtle reasons, write it down —
  otherwise someone proposes GraphQL again in six months.
