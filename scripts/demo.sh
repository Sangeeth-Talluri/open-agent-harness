#!/usr/bin/env bash
# End-to-end scripted demo for OpenAgentHarness.
#
# 1. Runs the in-process demo (examples/demo.rs): the real agent loop
#    driven by a fake provider — tool use, then a token budget stops
#    the run, and an OpenAgentEval-format trace is exported.
# 2. Runs the same flow through the actual `oah` CLI with
#    examples/script.json.
#
# No real API keys are used and no real model calls are made. This
# verifies plumbing, not model skill.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

echo "=== demo 1: in-process (cargo run --example demo) ==="
cargo run --quiet --example demo

echo
echo "=== demo 2: the oah CLI with the fake provider ==="
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cargo run --quiet --bin oah -- run \
  --provider fake \
  --script examples/script.json \
  --cwd "$WORK" \
  --session "$WORK/session.jsonl" \
  --trace-out "$WORK/trace.json" \
  "Create hello.txt and show me its contents."
echo "--- files the run produced ---"
ls -la "$WORK"
echo "--- hello.txt ---"
cat "$WORK/hello.txt"
echo "--- trace head ---"
head -c 600 "$WORK/trace.json"
echo
echo "demo OK"
