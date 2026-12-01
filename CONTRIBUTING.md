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
  one sitting (pi's lesson). New controls belong in config + the
  existing enforcement points (tool gate, budget checks, verify), not
  in special cases inside the loop.

## Workflow

1. Fork, branch, change.
2. `cargo build --all-targets && cargo test`
3. Run the demo: `bash scripts/demo.sh`
4. Open a PR describing what changed and how it was verified.

## Known blocker

There is no `.github/workflows` CI yet: the maintainer's GitHub token
lacks the `workflow` scope, so workflow files cannot be pushed from
the maintainer's environment. If you can add CI from yours, that PR is
very welcome.
