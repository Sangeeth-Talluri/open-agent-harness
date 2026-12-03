# GLOSSARY.md Format

## Structure

```md
# {Context Name}

{One or two sentence description of what this context is and why it exists.}

## Language

**Order**:
{A one or two sentence description of the term}
_Avoid_: Purchase, transaction

**Invoice**:
A request for payment for an **Order**, sent to its **Customer** after delivery.
_Avoid_: Bill, payment request

**Customer**:
A person or organization that places an **Order**.
_Avoid_: Client, buyer, account
```

## Rules

- **Take a position.** When several words compete for one
  concept, choose the best, and park the losers under
  `_Avoid_` so nobody revives them by accident.
- **Keep definitions tight.** One or two sentences. Say what
  the term *is*; how it behaves belongs elsewhere.
- **Bold sibling terms.** When a definition mentions another
  glossary term, write it as `**Order**`, and let the
  sentence itself carry how the two relate.
- **Project terms only.** A glossary entry must be a concept
  specific to this project's context. General programming
  vocabulary — timeouts, error types, utility patterns — stays
  out, however heavily the project uses it. Before adding a
  term, ask whether it is unique to this context or just
  general programming; only the former belongs.
- **Group when clusters emerge.** Natural families of terms
  get subheadings; a single cohesive area can stay a flat
  list.

## Single vs multi-context repos

**Single context (most repos):** one `GLOSSARY.md` at the
repo root.

**Multiple contexts:** a `GLOSSARY-MAP.md` at the root lists
the contexts, where each lives, and how they relate:

```md
# Glossary Map

## Contexts

- [Ordering](./src/ordering/GLOSSARY.md): receives and tracks customer orders
- [Billing](./src/billing/GLOSSARY.md): generates invoices and processes payments
- [Fulfillment](./src/fulfillment/GLOSSARY.md): manages warehouse picking and shipping

## Relationships

- **Ordering → Fulfillment**: Ordering emits `OrderPlaced` events; Fulfillment consumes them to start picking
- **Fulfillment → Billing**: Fulfillment emits `ShipmentDispatched` events; Billing consumes them to generate invoices
- **Ordering ↔ Billing**: Shared types for `CustomerId` and `Money`
```

Which structure applies is inferred, not configured:

- A `GLOSSARY-MAP.md` means multiple contexts — read it to
  find them.
- Only a root `GLOSSARY.md` means a single context.
- Neither file means the repo has no glossary yet — create a
  root `GLOSSARY.md` lazily when the first term resolves.

With several contexts, work out which one the current topic
belongs to. If that is genuinely unclear, ask.
