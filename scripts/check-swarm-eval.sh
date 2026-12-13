#!/usr/bin/env bash
set -euo pipefail

# Run the offline workflow eval suites: the loop template through the workflow executor, a
# negative control the loop judge and the independent oracle must reject, a definition file
# graded by its delivered answer, and the command-executor oracle and scheduler calibrations.
# The live suites (fixtures/evals/swarm/coding.toml, representative-v1-*.toml) need a real
# model and are run by hand.

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp_root="${TMPDIR:-/tmp}"
work="$(mktemp -d "${tmp_root%/}/bcode-swarm-eval.XXXXXX")"

if [[ -n "${BCODE_SWARM_EVAL_BINARY:-}" ]]; then
    bcode="${BCODE_SWARM_EVAL_BINARY}"
    if [[ "${bcode}" != /* || ! -x "${bcode}" ]]; then
        echo "BCODE_SWARM_EVAL_BINARY must name an executable absolute path" >&2
        exit 1
    fi
else
    cargo build -p bcode --bin bcode --features app,static-bundled-plugins,static-bundled-fake-provider-plugin
    bcode="${root}/target/debug/bcode"
fi
printf 'swarm eval binary: %s\n' "${bcode}"

mkdir -p "${work}/home" "${work}/xdg" "${work}/state"
cat >"${work}/bcode.toml" <<'TOML'
[plugins]
enabled = ["bcode.fake-provider", "bcode.filesystem", "bcode.default-agents", "bcode.shell", "bcode.loop", "bcode.workflow"]

[model]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[model.prompt_cache]
mode = "off"
TOML

# Preserve reports on either outcome; release heavy runtime snapshots only after fencing.
cleanup_runtime() {
    local status=$?
    trap - EXIT
    python3 "${root}/scripts/cleanup-eval-runtime.py" "${bcode}" "${work}" || echo "runtime cleanup incomplete; scratch preserved" >&2
    exit "${status}"
}
trap cleanup_runtime EXIT

run() {
    env -i \
        PATH="${PATH}" \
        HOME="${work}/home" \
        TMPDIR="${tmp_root}" \
        XDG_CONFIG_HOME="${work}/xdg" \
        BCODE_CONFIG="${work}/bcode.toml" \
        BCODE_STATE_DIR="${work}/state" \
        "${bcode}" "$@"
}

for suite in offline false-completion oracle-calibration scheduling; do
    run eval validate "${root}/fixtures/evals/swarm/${suite}.toml"
done
run eval validate "${root}/fixtures/evals/workflow/definitions.toml"

run eval run "${root}/fixtures/evals/swarm/offline.toml" \
    --output-root "${work}/runs" --run-id offline --fail-under-pass-rate 1
run eval run "${root}/fixtures/evals/swarm/false-completion.toml" \
    --output-root "${work}/runs" --run-id false-completion --fail-under-pass-rate 1
run eval run "${root}/fixtures/evals/workflow/definitions.toml" \
    --output-root "${work}/runs" --run-id definitions --fail-under-pass-rate 1
run eval run "${root}/fixtures/evals/swarm/scheduling.toml" \
    --output-root "${work}/runs" --run-id scheduling --fail-under-pass-rate 1

if run eval run "${root}/fixtures/evals/swarm/oracle-calibration.toml" \
    --output-root "${work}/runs" --run-id oracle-calibration --fail-under-pass-rate 1; then
    echo 'ERROR: broken coding control was accepted' >&2
    exit 1
fi
python3 - "${work}/runs/oracle-calibration/summary.json" <<'PY'
import json, sys
result = json.load(open(sys.argv[1]))
variants = {variant['variant_id']: variant for variant in result['variants']}
assert variants['single']['pass_rate'] == 1
assert variants['broken']['pass_rate'] == 0
print('coding oracle accepts corrected code and rejects broken code')
PY

python3 - "${work}/runs" <<'PY'
import json, pathlib, sys
runs = pathlib.Path(sys.argv[1])
def result(run, case, variant):
    path = runs / run / 'cases' / case / 'variants' / variant / 'repetitions' / '0001' / 'result.json'
    return json.loads(path.read_text())
smoke = result('offline', 'retained-contribution', 'loop')
assert smoke['measurements']['workflow.completion_claimed'] == 1
control = result('false-completion', 'missing-artifact', 'loop')
assert control['measurements']['workflow.completion_claimed'] == 0
assert control['measurements']['workflow.iterations'] == 2
steps = json.loads((runs / 'definitions' / 'cases' / 'two-and-two' / 'variants' / 'definition'
                    / 'repetitions' / '0001' / 'workflow-steps.json').read_text())
assert {step['step_key'] for step in steps} >= {'compute', 'deliver'}
print('loop completion accepted with evidence, rejected without it; step outputs captured')
PY

echo "swarm eval artifacts retained: ${work}"
