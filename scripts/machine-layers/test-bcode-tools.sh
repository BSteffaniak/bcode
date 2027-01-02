#!/usr/bin/env bash
# Offline behavioral tests for the tools installed by bcode.sh.
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
sha=$(printf '%040d' 7)
stubs="$root/stubs"
fixtures="$root/fixtures"
mkdir -p "$stubs" "$fixtures/nextest"

cat >"$fixtures/nextest/cargo-nextest" <<'EOF'
#!/usr/bin/env bash
echo 'cargo-nextest 0.9.155 (offline fixture)'
EOF
chmod +x "$fixtures/nextest/cargo-nextest"
tar -czf "$fixtures/cargo-nextest.tar.gz" -C "$fixtures/nextest" cargo-nextest
cat >"$fixtures/taplo" <<'EOF'
#!/usr/bin/env bash
echo 'taplo 0.10.0'
EOF
gzip -c "$fixtures/taplo" >"$fixtures/taplo.gz"

cat >"$stubs/trim-target" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ -n ${TMPDIR:-} && -d $TMPDIR ]] && find "$TMPDIR" -mindepth 1 -print -quit | grep -q .; then
    echo 'temporary tool files remained in TMPDIR before trim-target' >&2
    find "$TMPDIR" -mindepth 1 >&2
    exit 1
fi
EOF
cat >"$stubs/settle-target" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat >"$stubs/git" <<EOF
#!/usr/bin/env bash
set -euo pipefail
if [[ \${1:-} == rev-parse && \${2:-} == HEAD ]]; then
    printf '%s\n' '$sha'
    exit 0
fi
exit 1
EOF
cat >"$stubs/uname" <<'EOF'
#!/usr/bin/env bash
if [[ ${1:-} == -m ]]; then
    echo x86_64
    exit 0
fi
exit 1
EOF
cat >"$stubs/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
url=
output=
while (($#)); do
    case $1 in
    -o)
        output=$2
        shift 2
        ;;
    https://*)
        url=$1
        shift
        ;;
    *)
        shift
        ;;
    esac
done
[[ -n $url && -n $output ]]
printf '%s\n' "$url" >>"$CURL_LOG"
case $url in
*github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.155/cargo-nextest-0.9.155-x86_64-unknown-linux-gnu.tar.gz)
    cp "$FIXTURE_NEXTEST" "$output"
    ;;
*github.com/tamasfe/taplo/releases/download/0.10.0/taplo-linux-x86_64.gz)
    cp "$FIXTURE_TAPLO" "$output"
    ;;
*)
    echo "unexpected download: $url" >&2
    exit 1
    ;;
esac
EOF
cat >"$stubs/sha256sum" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
line=$(cat)
hash=${line%%  *}
path=${line#*  }
case $path in
*cargo-nextest.tar.gz) expected=57a03a92e0777006803c182d1008645f63970ee1a6ccba205f06ae9971d3ded3 ;;
*taplo-linux-x86_64.gz) expected=8fe196b894ccf9072f98d4e1013a180306e17d244830b03986ee5e8eabeb6156 ;;
*)
    echo "unexpected checksum target: $path" >&2
    exit 1
    ;;
esac
[[ $hash == "$expected" ]] || {
    echo "checksum mismatch for $path" >&2
    exit 1
}
EOF
cat >"$stubs/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"$CARGO_LOG"
if [[ ${1:-} == install ]]; then
    version=
    root=
    previous=
    for argument in "$@"; do
        case $previous in
        --version) version=$argument ;;
        --root) root=$argument ;;
        esac
        previous=$argument
    done
    [[ -n $version && -n $root ]]
    mkdir -p "$root/bin"
    printf '#!/usr/bin/env bash\necho "clippier %s"\n' "$version" >"$root/bin/clippier"
    chmod +x "$root/bin/clippier"
    exit 0
fi
if [[ " $* " == *" --release "* && " $* " == *" -p bcode "* && -n ${CARGO_TARGET_DIR:-} ]]; then
    mkdir -p "$CARGO_TARGET_DIR/release"
    printf '#!/usr/bin/env bash\necho "bcode offline fixture"\n' >"$CARGO_TARGET_DIR/release/bcode"
    chmod +x "$CARGO_TARGET_DIR/release/bcode"
fi
EOF
chmod +x "$stubs/"*

run_bcode() {
    local home=$1 case_root=$2
    env -i \
        HOME="$home" \
        TMPDIR="$case_root/tmp" \
        PATH="$PATH" \
        CARGO_LOG="$case_root/cargo.log" \
        CURL_LOG="$case_root/curl.log" \
        FIXTURE_NEXTEST="$fixtures/cargo-nextest.tar.gz" \
        FIXTURE_TAPLO="$fixtures/taplo.gz" \
        bash "$repo/scripts/machine-layers/bcode.sh" >>"$case_root/log" 2>&1
}

case_one() {
    local name=$1 stale=$2
    local case_root="$root/$name"
    local home="$case_root/home"
    local installs downloads
    mkdir -p "$home/.cargo/bin" "$case_root/tmp"
    cp "$stubs/"* "$home/.cargo/bin/"
    printf '#!/usr/bin/env bash\necho "taplo 0.10.0"\n' >"$home/.cargo/bin/taplo"
    chmod +x "$home/.cargo/bin/taplo"
    if [[ $stale == stale ]]; then
        mkdir -p "$home/.local/bin"
        printf '#!/usr/bin/env bash\necho "taplo 0.9.0"\n' >"$home/.local/bin/taplo"
        chmod +x "$home/.local/bin/taplo"
    fi
    : >"$case_root/cargo.log"
    : >"$case_root/curl.log"
    if ! run_bcode "$home" "$case_root"; then
        cat "$case_root/log"
        return 1
    fi
    for tool in bcode clippier cargo-nextest taplo; do
        [[ -x $home/.local/bin/$tool ]] || {
            echo "missing $tool in kept path" >&2
            cat "$case_root/log"
            return 1
        }
    done
    [[ $("$home/.local/bin/clippier" --version) == 'clippier 0.5.0' ]]
    [[ $("$home/.local/bin/cargo-nextest" --version) == 'cargo-nextest 0.9.155 (offline fixture)' ]]
    [[ $("$home/.local/bin/taplo" --version) == 'taplo 0.10.0' ]]
    grep -Fq 'https://github.com/tamasfe/taplo/releases/download/0.10.0/taplo-linux-x86_64.gz' "$case_root/curl.log"
    grep -Fq 'https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.155/cargo-nextest-0.9.155-x86_64-unknown-linux-gnu.tar.gz' "$case_root/curl.log"
    grep -q '^install --locked --version 0.5.0 clippier ' "$case_root/cargo.log"
    installs=$(grep -c '^install ' "$case_root/cargo.log")
    downloads=$(wc -l <"$case_root/curl.log")
    if ! run_bcode "$home" "$case_root"; then
        cat "$case_root/log"
        return 1
    fi
    [[ $(grep -c '^install ' "$case_root/cargo.log") == "$installs" ]]
    [[ $(wc -l <"$case_root/curl.log") == "$downloads" ]]
}

case_one missing-local missing
case_one stale-local stale
echo 'Offline Bcode tool tests passed.'
