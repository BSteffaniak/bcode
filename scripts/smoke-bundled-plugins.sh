#!/usr/bin/env bash
set -euo pipefail

# Smoke tests own isolated process state and must not inherit the invoking daemon.
unset BCODE_DAEMON_LOG BCODE_IPC_ENDPOINT BCODE_IPC_ENDPOINT_NAMESPACE

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
workdir="$(mktemp -d /tmp/bcode-smoke.XXXXXX)"
install_root="${root}/target/debug/plugins"
fs_plugin_dir="${install_root}/bcode.filesystem"
shell_plugin_dir="${install_root}/bcode.shell"
openai_plugin_dir="${install_root}/bcode.openai-compatible"
default_agents_plugin_dir="${install_root}/bcode.default-agents"
cleanup() {
    rm -rf "${workdir}"
    rm -rf \
        "${fs_plugin_dir}" \
        "${shell_plugin_dir}" \
        "${openai_plugin_dir}" \
        "${default_agents_plugin_dir}"
}
trap cleanup EXIT
export BCODE_STATE_DIR="${workdir}/state"

cd "${root}"

cargo build --quiet -p bcode --features distribution
./scripts/install-bundled-plugins.sh "${install_root}" >/dev/null

export XDG_CONFIG_HOME="${workdir}/config"
export BCODE_CONFIG="${workdir}/bcode.toml"
cat >"${BCODE_CONFIG}" <<EOF
[plugins]
enabled = ["bcode.filesystem", "bcode.shell", "bcode.openai-compatible", "bcode.default-agents"]
EOF

# `--root` names the installed libraries: without it, `plugin invoke` would reach the plugins
# bundled in this program and pass whatever was installed.
bcode() {
    local command="$1"
    shift
    "${root}/target/debug/bcode" plugin "${command}" --root "${install_root}" "$@"
}

bcode check >/dev/null
for plugin in bcode.filesystem bcode.shell bcode.openai-compatible bcode.default-agents; do
    bcode list | grep "${plugin}" >/dev/null
done
for service in filesystem-paths/v1 tool/v2 model-provider/v1 agent-profile/v1; do
    bcode services | grep "${service}" >/dev/null
done
# Generated contracts take JSON through the schema their plugin declares.
bcode invoke bcode.openai-compatible model-provider/v1 models '{"request":{}}' | grep '"provider_id":"openai"' >/dev/null
bcode invoke bcode.shell tool/v2 list_tools | grep '"name":"shell.run"' >/dev/null
bcode invoke bcode.filesystem tool/v2 list_tools | grep '"name":"filesystem.write"' >/dev/null

echo "smoke-bundled-plugins: PASS"
