# Deepening

How to merge a cluster of shallow modules into one deep module
without making the result untestable. Uses the vocabulary of
[SKILL.md](SKILL.md) throughout: **module**, **interface**,
**seam**, **adapter**.

## Sort the dependencies first

Before deepening anything, classify what the candidate depends
on. The class decides how the finished module gets tested
across its seam.

### 1. In-process

Plain computation and in-memory state; no I/O at all. These
can always be deepened: fold the modules together and test
straight through the new interface. No adapter is needed.

### 2. Local-substitutable

Dependencies with a local stand-in that runs in the test suite
(an embedded database in place of the server, an in-memory
filesystem). Deepenable when the stand-in exists. The tests
run against the stand-in; the seam stays internal, and the
module's external interface needs no port for it.

### 3. Remote but owned (ports & adapters)

Your own services on the far side of a network boundary:
internal APIs, sibling microservices. Cut a **port** — an
interface — at the seam. The deep module keeps the logic; the
transport arrives as an injected **adapter**. Tests substitute
an in-memory adapter; production plugs in the HTTP, gRPC, or
queue adapter.

Recommendation shape: *"Put a port at the seam. Production
gets an HTTP adapter, tests get an in-memory one, and the
logic lives in a single deep module even though it deploys
across a network."*

### 4. True external (mock)

Third-party services outside your control — payment providers,
messaging platforms, and the like. The deepened module
receives the dependency through an injected port, and tests
supply a mock adapter.

## Seam discipline

- **One adapter means a hypothetical seam. Two adapters means
  a real one.** A port earns its existence only when at least
  two adapters are justified — production plus test is the
  usual pair. A seam with a single adapter is indirection
  wearing a costume.
- **Keep internal seams internal.** A deep module may have
  private joints that its own tests use. That is no reason to
  widen the interface: tests reaching an internal seam do not
  promote it to the external one.

## Testing strategy: replace, don't layer

- Once tests exist at the deepened module's interface, the old
  unit tests aimed at the shallow modules are dead weight.
  Delete them.
- Write the new tests against the deepened interface — the
  **interface is the test surface**.
- Assert on outcomes a caller can observe through the
  interface, never on internal state.
- A good test here survives an internal refactor untouched,
  because it describes behaviour. If rearranging the
  implementation breaks the test, the test was reaching past
  the interface.
