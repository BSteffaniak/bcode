#!/usr/bin/env bash
set -euo pipefail

# Behavioral tests for scripts/bmux-dev.sh. Each case runs the script inside a scratch git
# repository with a stub `cargo` on PATH, so no network, Cargo registry or real workspace is used.

script="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)/bmux-dev.sh"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/bmux-dev-test.XXXXXX")"
trap 'rm -rf "${scratch}"' EXIT
failures=0

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    failures=$((failures + 1))
}

# Creates a scratch workspace whose lock holds bmux_tui first and then enough other bmux_* packages
# that a downstream reader exiting early would SIGPIPE the producer.
make_repo() {
    local repo="$1" i
    mkdir -p "${repo}/scripts" "${repo}/bin"
    cp "${script}" "${repo}/scripts/bmux-dev.sh"
    cat >"${repo}/Cargo.toml" <<'EOF'
[workspace]

[patch.crates-io]
bmux_tui = { git = "https://github.com/BSteffaniak/bmux", branch = "master" }
EOF
    {
        printf '[[package]]\nname = "bmux_tui"\nversion = "0.1.0"\n'
        printf 'source = "git+https://github.com/BSteffaniak/bmux?branch=master#aaaa"\n\n'
        for i in $(seq 1 4000); do
            printf '[[package]]\nname = "bmux_extra_%s"\nversion = "0.1.0"\n' "${i}"
            printf 'source = "git+https://github.com/BSteffaniak/bmux?branch=master#aaaa"\n\n'
        done
    } >"${repo}/Cargo.lock"
    # Stub cargo: `update` advances every locked BMUX revision and records that it ran.
    cat >"${repo}/bin/cargo" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>cargo.calls
if [[ "$1" == update ]]; then
    sed 's/#aaaa"/#bbbb"/' Cargo.lock >Cargo.lock.new && mv Cargo.lock.new Cargo.lock
fi
EOF
    chmod +x "${repo}/bin/cargo"
    git -C "${repo}" init -q
    git -C "${repo}" add Cargo.toml Cargo.lock scripts
    git -C "${repo}" -c user.name=test -c user.email=test@example.com commit -qm init
}

run_update() {
    local repo="$1"
    (cd "${repo}" && PATH="${repo}/bin:${PATH}" BMUX_DEV_PATH=/nonexistent bash scripts/bmux-dev.sh update)
}

# `update` with the override already off must still run `cargo update` and report the new rev.
case_update_when_off() {
    local repo="${scratch}/off" out
    make_repo "${repo}"
    if ! out="$(run_update "${repo}" 2>&1)"; then
        fail "update with the override off exited non-zero: ${out}"
        return
    fi
    grep -qx 'update -p bmux_tui' "${repo}/cargo.calls" 2>/dev/null ||
        fail "update with the override off did not run cargo update"
    printf '%s' "${out}" | grep -q 'BMUX rev updated: aaaa -> bbbb' ||
        fail "update did not report the new revision: ${out}"
}

# A second `update` over an already bumped (uncommitted) lock is not an error.
case_update_twice() {
    local repo="${scratch}/twice" out
    make_repo "${repo}"
    run_update "${repo}" >/dev/null 2>&1 || true
    if ! out="$(run_update "${repo}" 2>&1)"; then
        fail "second update exited non-zero: ${out}"
        return
    fi
    [[ "$(grep -cx 'update -p bmux_tui' "${repo}/cargo.calls")" -eq 2 ]] ||
        fail "second update did not run cargo update"
}

# `status` reports the locked bmux_tui revision from a large lock.
case_status_reports_rev() {
    local repo="${scratch}/status" out
    make_repo "${repo}"
    if ! out="$(cd "${repo}" && PATH="${repo}/bin:${PATH}" bash scripts/bmux-dev.sh status 2>&1)"; then
        fail "status exited non-zero: ${out}"
        return
    fi
    printf '%s' "${out}" | grep -q 'bmux_tui rev aaaa' || fail "status did not report the rev: ${out}"
}

# What else comes from a repository of which BMUX moved some packages moves too.
case_update_moves_a_whole_source() {
    local repo="${scratch}/split"
    make_repo "${repo}"
    cat >>"${repo}/Cargo.lock" <<'EOF'

[[package]]
name = "moved"
version = "0.6.0"
source = "git+https://example.com/both?branch=master#aaaa"

[[package]]
name = "left_behind"
version = "0.6.0"
source = "git+https://example.com/both?branch=master#cccc"

[[package]]
name = "unrelated"
version = "1.0.0"
source = "git+https://example.com/other?branch=master#dddd"
EOF
    git -C "${repo}" -c user.name=test -c user.email=test@example.com commit -qam split
    run_update "${repo}" >/dev/null 2>&1 || fail "update of a split source exited non-zero"
    grep -qx 'update -p moved@0.6.0 -p left_behind@0.6.0' "${repo}/cargo.calls" ||
        fail "update left packages of a moved source behind: $(cat "${repo}/cargo.calls")"
}

case_update_when_off
case_update_twice
case_update_moves_a_whole_source
case_status_reports_rev

if [[ "${failures}" -ne 0 ]]; then
    printf '%s bmux-dev test(s) failed\n' "${failures}" >&2
    exit 1
fi
printf 'bmux-dev tests passed\n'
