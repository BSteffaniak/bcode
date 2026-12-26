#!/usr/bin/env bash
set -euo pipefail

# Checks own disposable Bcode state: never the user's daemons, images or sessions.
state_dir="$(mktemp -d "${TMPDIR:-/tmp}/bcode-check-state.XXXXXX")"
trap 'rm -rf "${state_dir}"' EXIT
export BCODE_STATE_DIR="${state_dir}"

# A run ID that exists is refused, so drop the results of the last check.
rm -rf target/bcode-evals/runs/ci-edit-tools
cargo run -p bcode -- eval validate fixtures/evals/edit-tools/suite.toml
cargo run -p bcode -- eval run fixtures/evals/edit-tools/suite.toml --run-id ci-edit-tools --fail-under-pass-rate 1.0
cargo run -p bcode -- eval compare target/bcode-evals/runs/ci-edit-tools --markdown target/bcode-evals/runs/ci-edit-tools/comparison.md --fail-under-pass-rate 1.0
