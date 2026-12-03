# Contributing

Thanks for your interest in OpenAgentHarness.

## Ground rules

- **Tests are the gate.** `cargo test` must pass. New behaviour needs a
  test; bug fixes need a regression test. Provider changes must be
  covered against the mock-server integration tests — no real API keys
  are needed (or wanted) in tests.
- **Honesty rules are load-bearing.** Unknown costs stay unknown
  (`None`, never `0.0`-as-free); checks must report checked-counts;
  scripted/fake results must be labelled as plumbing verification, not
  model skill. PRs that blur these lines will be asked to rework.
- **Never commit secrets.** Tests use fake credentials only. The
  credential store format is documented in docs/AUTH.md; don't add
  code paths that print or log secret values.
- **Keep the loop small.** The agent loop is meant to stay readable in
  one sitting. New controls belong in config + the
  existing enforcement points (tool gate, budget checks, verify), not
  in special cases inside the loop.
- **Surgical changes.** Every changed line should trace to the issue
  or feature at hand. No drive-by reformatting or refactoring of
  unrelated code in the same PR; clean up only the orphans your own
  change created. State your assumptions in the PR description —
  these conventions are the project's own `coding-discipline` skill,
  applied to the project itself.
- **Presentation contract.** Rich CLI rendering is TTY-only; piped
  stdout stays byte-for-byte plain and parseable (tests assert this).
  Progress goes to stderr only.
- **No new dependencies without a reason.** The UI layer and HTTP
  plumbing are hand-rolled on purpose; justify any new crate in the
  PR description.
- **No people's names in docs or skills.** Ideas are welcome from
  anywhere; write them in original wording and describe the
  mechanic, not the source.

## Workflow

1. Fork, branch, change.
2. `cargo build --all-targets && cargo test`
3. Run the demo: `bash scripts/demo.sh`
4. Open a PR describing what changed and how it was verified.

## CI

There is no per-push CI by design. The release workflow
(`.github/workflows/release.yml`) builds the four platform binaries
and publishes a release on each version tag; `cargo test` locally is
the gate for changes.

## Conduct and security

Participation is covered by [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
For anything security-sensitive, follow [SECURITY.md](SECURITY.md)
instead of opening a public issue.
