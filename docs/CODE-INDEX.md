# The built-in code index

oah ships with structural understanding of the repository it is
working in — no third-party indexer to install, no language
server to configure, no service to run. When `oah run` or
`oah chat` starts inside a Git repository, the harness builds or
refreshes a tree-sitter index of the repo and gives the agent
three tools over it:

- **`code_map`** — a ranked, token-budgeted structural map of
  the repo: the important files, their key symbols, the routes
  they serve, and the outbound HTTP calls they make. Optional
  `focus` text ranks the map by relevance to the task.
- **`code_search`** — structural search: where a symbol is
  defined, and who calls it, across the whole repo.
- **`code_deps`** — dependency relations: for a file, what it
  depends on and what depends on it (plus its HTTP surface);
  for a symbol, its definition, what it calls, and who calls
  it — the blast radius before an edit.

The same index backs the `oah code` CLI:

```
oah code index                 # build/refresh + stats
oah code map [--focus <text>] [--budget <chars>]
oah code search <symbol> [--kind defs|refs|all]
oah code deps <path-or-symbol>
```

(`oah map` without `code` is the wayfinder — a different
feature; the code index lives under `oah code`.)

## Design

The pipeline follows the shape the field converged on for
repo-level context — extract structure with a real parser,
build a graph, rank it, and render to a budget — implemented
natively in the harness:

1. **Walk.** In a Git work tree, the file list is
   `git ls-files --cached --others --exclude-standard`, so
   `.gitignore` is honored exactly (tracked files plus
   untracked-but-not-ignored ones). Outside Git, a plain walk
   skips the usual vendor/build directories (`target/`,
   `node_modules/`, `vendor/`, `dist/`, …). Only files in the
   covered languages are candidates.
2. **Extract.** Each file is parsed with tree-sitter (real
   ASTs, error-tolerant) and walked by a per-language extractor
   that records:
   - **definitions** — functions, methods, types, constants,
     modules, with a one-line signature and the enclosing
     definition as container;
   - **references** — call sites, each with its enclosing
     definition;
   - **imports** — as written, then resolved to files (below);
   - **the HTTP surface** — route definitions and outbound
     client calls whose target is a string literal (a dynamic
     target is recorded as `<dynamic>`).
3. **Store.** The index is one JSON file per repository under
   the data dir (`<data>/oah/code-index/<hash-of-repo-root>.json`),
   keyed by the canonical repo root. Every file entry carries
   the sha256 of its bytes.
4. **Refresh.** On the next run, files whose hash is unchanged
   are reused untouched; only new/changed files are re-parsed;
   deleted files drop out. Import resolution is then re-run
   over the whole set — it is cheap string work, so adding a
   file fixes up imports that pointed at it without re-parsing
   anything. A no-change refresh of a mid-size repo is a
   fraction of a second; a cold build of ~40k lines takes
   about two seconds.
5. **Rank.** The map ranks files with personalized PageRank
   over the reference graph: an edge runs from a referencing
   file to the file defining the referenced symbol, weighted by
   the square root of the reference count (so a symbol used 100
   times does not drown one used 10). A `focus` query
   concentrates the restart distribution on files whose paths
   or symbols mention the focus words and boosts edges into
   mentioned symbols. The rendered map fills a strict character
   budget (default 8000) and marks truncation honestly.

### Resolution, honestly

References are **name-based** — there is no type inference and
no macro expansion. A reference resolves in tiers:

1. a definition in the same file;
2. definitions in files the referencing file imports (imports
   are resolved per language: Rust `crate::`/`super::` module
   paths, Python dotted and relative imports, JS/TS relative
   specifiers with extension and `/index` probing, Go import
   paths under the `go.mod` module, Java package + class name);
3. the name's definitions when they live in exactly one file
   in the repo.

A name defined in several files, with no import to pin it,
resolves to nothing rather than to every candidate: crediting
all candidates floods dependency answers with false edges for
common method names (`new`, `default`, `run`). Precision over
recall, stated plainly.

### Why the index is not in the Agent Graph

The Agent Graph is a provenance store: runs, verdicts,
discoveries, lessons, guarded by invariants (`oah graph
check`). Index entries are derived, high-volume, and
rebuildable at any time — cache data, not provenance. Pouring
thousands of symbol nodes into the graph would swamp its
checks and blur what it is for. The two stores answer
different questions and stay separate on purpose.

## Language coverage

All covered languages get full tree-sitter AST extraction —
none is regex-parsed. Depth differs in the HTTP patterns and
in resolution, stated per language:

| Language | Definitions | References | Import resolution | HTTP surface |
|---|---|---|---|---|
| Rust | fns, methods, structs, enums, traits, unions, type aliases, consts, statics, mods, macros | calls, method calls, macro invocations | `crate::`/`super::`/`self::` module paths → files | axum `.route()`, actix/rocket `#[get]`-style attributes; `reqwest::`/`ureq::` calls, verb methods on URL literals |
| Python | functions, methods, classes, module/class constants | calls, attribute calls | dotted + relative imports → modules/packages | Flask/FastAPI decorators, Django `path()`; `requests`/`httpx` calls, `urlopen` |
| JS / TS / TSX | functions, methods, classes, interfaces, type aliases, enums, function-valued consts | calls, method calls, `new` | relative specifiers only (bare = package) | Express-style `app.get('/…')`; `fetch`, `axios`, verb calls on URL literals |
| Go | functions, methods, types, package consts/vars | calls, selector calls | import paths under the `go.mod` module → directories | `http.HandleFunc`/`Handle`, framework `r.GET("/…")`; `http.Get/Post/Head` |
| Java | classes, interfaces, enums, records, methods, constructors | method invocations, `new` | package + class name → file | Spring `@GetMapping` family + `@RequestMapping`; RestTemplate calls, OkHttp `.url()` |

## Configuration

```toml
[code]
code_index = true        # set false to opt out entirely
max_files = 5000         # index size cap; truncation is reported
max_file_bytes = 1048576 # larger files are skipped, and counted
map_max_chars = 8000     # code_map / `oah code map` budget
```

`oah run --no-code-index` / `oah chat --no-code-index` opts out
for one run. When indexing happens at run start, a one-line
notice goes to **stderr** (stdout stays byte-clean for pipes):
`[oah] code index: 67 files, 2113 symbols (67 parsed, 0 reused)`.
A refresh with no changes prints nothing. Index failures never
fail the run — the agent continues without the tools, exactly
as it did before the index existed.

## Limits

- **Name-based resolution** (above): dynamic dispatch, trait
  method resolution, and same-named symbols in several files
  are approximated or left unresolved — never guessed.
- **HTTP detection is pattern-based.** Routes or calls built
  from variables, string concatenation, or frameworks whose
  shapes are not listed above are missed; a non-literal target
  is recorded as `<dynamic>` only when the call shape itself
  is recognized.
- **Macros** are not expanded: Rust macro-generated items do
  not appear, and macro invocations are recorded as references
  under the macro's name only.
- **Caps**: files beyond `max_files` (sorted order) are not
  indexed and the truncation is reported; files over
  `max_file_bytes` are skipped and counted in `oah code index`
  output.
- **Freshness**: the index refreshes at run/chat start and via
  `oah code index`. Files changed mid-session are picked up on
  the next refresh, not live.
- The parsers are tree-sitter grammars for Rust, Python,
  JavaScript, TypeScript/TSX, Go, and Java. Other languages
  are not indexed yet — the file list simply skips them.
