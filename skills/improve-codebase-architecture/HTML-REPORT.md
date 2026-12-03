# HTML Report Format

The architecture review is a single self-contained HTML file
written to the OS temp directory. Tailwind and Mermaid both
load from CDNs. Mermaid renders graph-shaped diagrams
reliably; hand-built divs and inline SVG carry the editorial
visuals (mass diagrams, cross-sections). Use both — a report
that leans on Mermaid alone starts to look generic.

## Scaffold

```html
<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <title>Architecture review for {{repo name}}</title>
    <script src="https://cdn.tailwindcss.com"></script>
    <script type="module">
      import mermaid from "https://cdn.jsdelivr.net/npm/mermaid@11/dist/mermaid.esm.min.mjs";
      mermaid.initialize({ startOnLoad: true, theme: "neutral", securityLevel: "loose" });
    </script>
    <style>
      /* small custom layer for things Tailwind doesn't cover cleanly:
         dashed seam lines, hand-drawn-feeling arrow heads, etc. */
      .seam { stroke-dasharray: 4 4; }
      .leak { stroke: #dc2626; }
      .deep { background: linear-gradient(135deg, #0f172a, #1e293b); }
    </style>
  </head>
  <body class="bg-stone-50 text-slate-900 font-sans">
    <main class="max-w-5xl mx-auto px-6 py-12 space-y-12">
      <header>...</header>
      <section id="candidates" class="space-y-10">...</section>
      <section id="top-recommendation">...</section>
    </main>
  </body>
</html>
```

## Header

Repo name, date, and a compact legend: solid box = module,
dashed line = seam, red arrow = leakage, thick dark box =
deep module. No introductory paragraph — straight into the
candidates.

## Candidate card

The diagrams do the persuading. Keep prose sparse and plain,
in the glossary terms of the `codebase-design` skill, without
ceremony.

Each candidate is one `<article>`:

- **Title**: short, naming the deepening (e.g. "Collapse the
  Order intake pipeline").
- **Badge row**: recommendation strength (`Strong` = emerald,
  `Worth exploring` = amber, `Speculative` = slate), plus a
  tag for the dependency category (`in-process`,
  `local-substitutable`, `ports & adapters`, `mock`).
- **Files**: a monospaced list, `font-mono text-sm`.
- **Before / After diagram**: the centrepiece — two columns,
  side by side. Patterns below.
- **Problem**: one sentence. What hurts.
- **Solution**: one sentence. What changes.
- **Wins**: bullets of at most six words each. e.g. "Tests hit
  one interface", "Pricing logic stops leaking", "Delete 4
  shallow wrappers".
- **ADR callout** (when applicable): a single line in an
  amber-tinted box.

No explanatory paragraphs. If a diagram needs a paragraph to
be understood, the diagram is wrong — redraw it.

## Diagram patterns

Match the pattern to the candidate, and vary them across the
report. Uniform diagrams are forgettable diagrams.

### Mermaid graph (the workhorse for dependencies / call flow)

Reach for a Mermaid `flowchart` or `graph` when the point is
"X calls Y calls Z, and look at the mess." Wrap it in a
Tailwind-styled card so it sits naturally in the page, and
use classDef to colour leakage edges red and the deep module
dark. Sequence diagrams suit "before: 6 round-trips; after:
1" stories.

```html
<div class="rounded-lg border border-slate-200 bg-white p-4">
  <pre class="mermaid">
    flowchart LR
      A[OrderHandler] --> B[OrderValidator]
      B --> C[OrderRepo]
      C -.leak.-> D[PricingClient]
      classDef leak stroke:#dc2626,stroke-width:2px;
      class C,D leak
  </pre>
</div>
```

### Hand-built boxes-and-arrows (when Mermaid's layout fights you)

Modules become `<div>`s with borders and labels; arrows
become inline SVG `<line>` or `<path>` elements positioned
absolutely over a relative container. This is the pattern for
an "after" diagram that should feel like one thick-bordered
deep module with greyed-out internals — a weight Mermaid
cannot render.

### Cross-section (good for layered shallowness)

Stack horizontal bands (`h-12 border-l-4`) to show the layers
a call passes through. Before: six thin layers, each doing
nothing. After: one thick band labelled with the consolidated
responsibility.

### Mass diagram (good for "interface as wide as implementation")

Two rectangles per module — one for interface surface area,
one for implementation. Before: the interface rectangle is
nearly as tall as the implementation rectangle (shallow).
After: the interface rectangle is short and the
implementation rectangle tall (deep).

### Call-graph collapse

Before: a tree of function calls drawn as nested boxes.
After: the same tree folded into a single box, the
now-internal calls faded inside it.

## Style guidance

- Editorial, not corporate-dashboard. Generous whitespace. A
  serif for headings is welcome (`font-serif` sits well with
  stone/slate).
- Colour with restraint: one accent (emerald or indigo), red
  reserved for leakage, amber for warnings.
- Keep diagrams around 320px tall so before/after pairs sit
  side by side without scrolling.
- Label modules inside diagrams with `text-xs uppercase
  tracking-wider`, so they read as schematic rather than UI.
- The only scripts are the Tailwind CDN and the Mermaid ESM
  import. Everything else is static: no application code, no
  interactivity beyond Mermaid's own rendering.

## Top recommendation section

One larger card: the candidate's name, one sentence on why it
goes first, and an anchor link to its card. Nothing more.

## Tone

Plain English and concise — but the architectural nouns and
verbs come from the `codebase-design` skill, and concision is
no excuse for drifting off them.

**Use exactly:** module, interface, implementation, depth,
deep, shallow, seam, adapter, leverage, locality.

**Never substitute:** component, service, unit (for module) ·
API, signature (for interface) · boundary (for seam) · layer,
wrapper (for module, when you mean module).

**Phrasings that fit the style:**

- "Order intake module is shallow: interface nearly matches
  the implementation."
- "Pricing leaks across the seam."
- "Deepen: one interface, one place to test."
- "Two adapters justify the seam: HTTP in prod, in-memory in
  tests."

**Wins bullets** state the gain in glossary terms:
*"locality: bugs concentrate in one module"*, *"leverage: one
interface, N call sites"*, *"interface shrinks; implementation
absorbs the wrappers"*. Do not write *"easier to maintain"* or
*"cleaner code"* — those phrases are not in the glossary and
have not earned their place.

No hedging, no throat-clearing, no "it's worth noting that…".
A sentence that could be a bullet becomes a bullet. A bullet
that could be cut gets cut. A term outside the
`codebase-design` glossary is a last resort, reached for only
after the glossary fails you.
