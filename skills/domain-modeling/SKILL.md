---
name: domain-modeling
description: Build and sharpen a project's domain model. Use when discussing codebase terminology, writing or editing a GLOSSARY.md, or recording or editing an ADR.
---

# Domain Modeling

Build the project's domain model deliberately, as design work
happens: challenge loose terms, invent scenarios that expose
fuzzy boundaries, and write terms and decisions down at the
moment they settle. That active work is this skill.
(Consulting `GLOSSARY.md` just to borrow its vocabulary is
not this skill — that is a one-line habit any skill can pick
up. Load this skill when the model itself is changing.)

## File structure

Most repositories carry a single context:

```
/├── GLOSSARY.md
├── docs/
│   └── adr/
│       ├── 0001-event-sourced-orders.md
│       └── 0002-postgres-for-write-model.md
└── src/
```

A `GLOSSARY-MAP.md` at the root signals several contexts; the
map says where each one lives:

```
/├── GLOSSARY-MAP.md
├── docs/
│   └── adr/                          ← system-wide decisions
├── src/
│   ├── ordering/
│   │   ├── GLOSSARY.md
│   │   └── docs/adr/                 ← context-specific decisions
│   └── billing/
│       ├── GLOSSARY.md
│       └── docs/adr/
```

Create files lazily — only when there is something to put in
them. No `GLOSSARY.md` yet? It appears when the first term is
resolved. No `docs/adr/` yet? It appears when the first ADR
earns its place.

## During the session

### Challenge against the glossary

The moment the user uses a word in a way that clashes with
`GLOSSARY.md`, stop and surface it: "Your glossary defines
'cancellation' as X, but that sentence needs it to mean Y.
Which one stands?"

### Sharpen fuzzy language

When a term is vague or doing double duty, propose one
precise canonical replacement: "You keep saying 'account' —
is that the Customer, or the User? In this codebase those are
different things."

### Discuss concrete scenarios

When relationships between concepts are on the table,
stress-test them with invented scenarios aimed at the edges:
cases that force the user to say exactly where one concept
ends and the next begins.

### Cross-reference with code

When the user describes how something behaves, check the code
before nodding along. If the two disagree, put the
contradiction on the table: "The code cancels whole Orders,
but you just described partial cancellation. Which is
correct?"

### Update GLOSSARY.md inline

When a term resolves, write it into `GLOSSARY.md` immediately
— do not collect a batch for later. The format lives in
[GLOSSARY-FORMAT.md](./GLOSSARY-FORMAT.md).

Keep the glossary pure: no implementation detail belongs in
it. It is not a spec, not a scratch pad, and not a home for
implementation decisions. It defines words, and nothing else.

### Offer ADRs sparingly

Propose an ADR only when all three conditions hold:

1. **Hard to reverse** — changing course later carries a real
   cost.
2. **Surprising without context** — a future reader will
   stare at the code and wonder why it is built this way.
3. **A real trade-off** — genuine alternatives existed and
   one was chosen for articulable reasons.

If any condition fails, skip the ADR. The format lives in
[ADR-FORMAT.md](./ADR-FORMAT.md).
