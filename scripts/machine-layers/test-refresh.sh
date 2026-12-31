#!/usr/bin/env bash
# Offline integration test. Use fresh job directories and a shared fake object store.
set -euo pipefail
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
mkdir "$root/bin" "$root/store"
cat >"$root/bin/boat" <<'EOF'
#!/usr/bin/env bash
case $1 in
list) echo '{"sandboxes":[{"id":"fixture","name":"base","labels":{"machine":"managed"},"state":"stopped"}]}' ;;
info) echo '{"sandbox":{"state":"running"}}' ;;
stop) touch "$root/stopped" ;;
*) exit 1 ;;
esac
EOF
cat >"$root/bin/curl" <<'EOF'
#!/usr/bin/env bash
set -eu
case $4 in
*integrity*) (cd "$root/bin" && sha256sum boat | sed 's/  boat$/  boat-linux-x64/') >"$6" ;;
*boat.dev*) cp "$root/bin/boat" "$6" ;;
*stable.toml) echo "[pkg.rustc]
version = \"$rust (abc 2026-01-01)\"" >"$6" ;;
*) exit 1 ;;
esac
EOF
cat >"$root/bin/git" <<'EOF'
#!/usr/bin/env bash
printf '%s\trefs/heads/master\n' "$bmux"
EOF
cat >"$root/bin/aws" <<'EOF'
#!/usr/bin/env bash
set -eu
file="$root/store/$8"
case $2 in
get-object)
    if [[ ! -f $file ]]; then echo '(NoSuchKey)' >&2; exit 1; fi
    cp "$file" "$9" ;;
put-object)
    if [[ $8 == machine-base/* ]]; then [[ $9 == --if-none-match && ! -f $file ]]; fi
    mkdir -p "$(dirname "$file")"
    cp "${!#}" "$file" ;;
*) exit 1 ;;
esac
EOF
cat >"$root/bin/bcode" <<'EOF'
#!/usr/bin/env bash
set -eu
if [[ $1 == s3-store ]]; then cat >/dev/null; exit 0; fi
[[ -z ${AWS_ACCESS_KEY_ID:-}${AWS_SECRET_ACCESS_KEY:-}${STORE_URL:-} ]]
echo "$*" >>"$root/calls"
echo 'layer rust: published 111 bytes'
echo 'base: layer rust (1 of 3) still runs, for 2 minutes' >&2
echo 'layer rust: reused 42 bytes' >&2
echo 'layer bcode: uploading' >&2
echo 'layer bcode: published 99 bytes' >&2
echo 'layer bmux: published 9 bytes https://secret.invalid' >&2
echo '::warning::secret' >&2
if [[ $fail != false ]]; then
    echo 'cannot publish rust: could not confirm sign-out on base: secret' >&2
    exit 1
fi
if [[ $PUBLICATION == v1 ]]; then
    sed 's/old/new/' "$root/old" >"$root/store/packs/rust+bcode+bmux/index.json"
else
    cp -R "$root/result/layers" "$root/store/"
fi
EOF
chmod +x "$root/bin/"*
sha=$(printf '%040d' 1)
bmux=$(printf '%040d' 2)
rust=1.95.0
force=false
fail=false
publication=v2
number=10
run() {
	env -i PATH="$root/bin:$PATH" root="$root" rust="$rust" bmux="$bmux" fail="$fail" \
		GITHUB_WORKSPACE="$PWD" GITHUB_SHA="$sha" GITHUB_RUN_NUMBER="$number" GITHUB_RUN_ID="1$number" \
		RUNNER_TEMP="$root/$number" GITHUB_STEP_SUMMARY="$root/summary" GITHUB_OUTPUT="$root/output" \
		PUBLICATION="$publication" FORCE="$force" BOAT_BASE_ID=fixture AWS_ACCESS_KEY_ID=fake \
		AWS_SECRET_ACCESS_KEY=fake STORE_URL=https://test.r2.cloudflarestorage.com/bucket \
		bash scripts/machine-layers/refresh.sh "$1" >>"$root/log" 2>&1 || {
		cat "$root/log"
		return 1
	}
}
run plan
grep -qx refresh=true "$root/output"
[[ ! -f $root/calls ]]
# Dry-run and publish retries resolve neither floating input again.
rust=1.96.0
bmux=$(printf '%040d' 3)
run plan
fail=true
if run publish >/dev/null; then exit 1; fi
run cleanup
[[ -f $root/stopped ]]
grep -qx 'machine prepare boat/base --profile dev --again --yes --hours 4 --composable --generation 10' "$root/calls"
grep -Fxq 'Layer publication blocked: remote sign-out unverified' "$root/summary"
grep -qx 'layer rust: reused 42 bytes' "$root/summary"
grep -qx 'layer bcode: uploading' "$root/summary"
grep -Fxq 'Uploaded 99 bytes; reused 42 bytes.' "$root/summary"
grep -qx 'layer bcode: published 99 bytes' "$root/summary"
if grep -Eq 'secret|111 bytes' "$root/log" "$root/summary"; then exit 1; fi
python3 - "$root" <<'PY'
import json, sys, tomllib
from pathlib import Path
root = Path(sys.argv[1])
config = root / '10/machine-base/config/bcode/bcode.toml'
layers = tomllib.loads(config.read_text())['plugins']['config']['bcode.machines']['layers']
assert layers['rust']['build_input'] == '1.95.0'
assert layers['bcode']['rebuild_revision'] == '1'.zfill(40)
assert layers['bmux']['rebuild_revision'] == '2'.zfill(40)
local = Path('scripts/machine-layers/README.md').read_text().split('```toml')[1].split('```')[0]
example = tomllib.loads(local)['plugins']['config']['bcode.machines']['layers']
result = root / 'result/layers/v2'
receipts = result / 'receipts/10'
receipts.mkdir(parents=True)
ms = []
for name, layer in layers.items():
    example[name]['script'] = example[name]['script'].replace('~/bcode', str(Path.cwd()))
    for key in set(layer) | set(example[name]):
        if key not in ('rebuild_revision', 'verify', 'build_input'):
            assert layer[key] == example[name][key]
    shared = dict(name=name, input=layer.get('build_input'), revision=layer.get('rebuild_revision'),
                  dependencies={k:k for k in layer.get('needs', [])}, platform='linux', build_id=name)
    ms.append(dict(**shared, generation=9 if name=='rust' else 10,
                   pack=dict(provider='boat', bytes=40, later=dict(bytes=2))))
    (receipts / f'{name}.json').write_text(json.dumps(dict(**shared, generation=10, bytes=42)))
(result / 'catalog.json').write_text(json.dumps(dict(version=2, manifests=ms)))
PY
fail=false
mv "$root/result/layers/v2/receipts/10/bmux.json" "$root/missing"
if run publish >/dev/null; then exit 1; fi
mv "$root/missing" "$root/result/layers/v2/receipts/10/bmux.json"
run publish
run publish
[[ $(wc -l <"$root/calls") -eq 3 ]]
# A fresh Rust release alone and a BMUX revision alone both require preparation.
number=11 bmux=$(printf '%040d' 2)
run plan
tail -1 "$root/output" | grep -qx refresh=true
number=15 rust=1.95.0 bmux=$(printf '%040d' 3)
run plan
tail -1 "$root/output" | grep -qx refresh=true
number=12 rust=1.95.0 bmux=$(printf '%040d' 2)
run plan
tail -1 "$root/output" | grep -qx refresh=false
# The same inputs with a broken dependency edge are not an unchanged graph.
catalog="$root/store/layers/v2/catalog.json"
jq '.manifests[1].dependencies.rust="wrong"' "$root/result/layers/v2/catalog.json" >"$catalog"
number=16
run plan
tail -1 "$root/output" | grep -qx refresh=true
cp "$root/result/layers/v2/catalog.json" "$catalog"
number=13 force=true fail=true
run plan
if run publish >/dev/null; then exit 1; fi
grep -q -- '--generation 13 --force-layers' "$root/calls"
number=8
run plan
tail -1 "$root/output" | grep -qx refresh=false
number=14 publication=v1 fail=false
base="$root/store/packs/rust+bcode+bmux"
mkdir -p "$base"
echo '{"version":1,"systems":[{"provider":"boat","parts":{"id":"old"}}]}' >"$root/old"
cp "$root/old" "$base/index.json"
run plan
run publish
run publish
tail -1 "$root/calls" | grep -qx 'machine prepare boat/base --profile dev --again --yes --hours 4'
jq -e '.rust=="1.95.0" and .pack=="new"' "$base/boat-revisions.json" >/dev/null
echo 'Offline refresh tests passed.'
