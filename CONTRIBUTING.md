# Contributing

Bcode is early-alpha software. Start with a focused issue or pull request describing the user-visible problem, current behavior, proposed change, and how you tested it. Do not include credentials or private session data.

## Development

Use stable Rust and Git. Follow [Getting started](docs/getting-started.md) for the terminal-agent build; the full distribution adds native build requirements. Read [AGENTS.md](AGENTS.md) and applicable [INVARIANTS.md](INVARIANTS.md) sections before changing architecture.

Keep changes domain-owned: reusable data contracts belong in their domain's model crates, behavior belongs in the owning service/plugin, and presentation must not leak into frontend-neutral APIs.

## Validation

Run `scripts/check.sh --plan` to see the commands for your change, then
`scripts/check.sh` to run them. Start from a checkout with Python 3.11+, Bash,
Git, stable Rust with Clippy and rustfmt, clippier, Taplo and cargo-nextest.
The [Bcode layer](scripts/machine-layers/README.md#contributor-tools) pins the
contributor tools. Use `clippier fmt` to apply formatting after inspecting the
changed files. The script checks formatting without writing it.

The default base is `origin/master`. Use `--base REF` to change it. The plan
includes committed changes since the merge base, local edits and untracked
files. Rust packages bring in their transitive dependents, including optional
and test dependencies. Manifest, lockfile and unknown paths select the whole
workspace. Formatting includes Markdown, but Markdown paths never widen the
runtime checks for a mixed change.

Use `--part fmt`, `check`, `lint`, `test`, `architecture`, `eval` or `scripts` to
run selected parts of the plan. Repeat the flag for several parts. The script
runs commands serially. Parts can run independently on separate prepared
machines with the same checkout. Run `scripts/check.sh --full` once before
landing. This includes architecture guards, the offline prompt-cache eval,
script regressions, default SDK checks and feature-gated application tests.
Nextest loads the repository's isolation and plugin setup. Some application
tests require a local OpenSSH server. Run additional checks specific to the
changed domain, including SDK examples and persistence tests where applicable.
Report failures and any checks that could not run.

On prepared Linux machines with less than 8 GiB free, checks skip busy
targets and reclaim space from the marked checkout target until 8 GiB is
available or candidates run out. Cleanup removes single-link hashed test
executables of at least 16 MiB and single-link build-unit executables of at
least 100 MiB, oldest first. This includes recently prepared builds. Cargo
can relink these files. Cleanup preserves hard-linked binaries and only
removes completed incremental sessions over seven days old. Plans never
clean or build.

### Measuring check time

Record elapsed time per part and total time for each task, including failed
attempts and time waiting for builds. Compare the previous workspace checks
with scoped checks on the same revisions, machine size and initial prepared
state. Count parallel waits once for elapsed time and sum machine time
separately. Compare totals over the same tasks against the 50% reduction goal.

For a separate cache experiment, use isolated runners with sccache installed,
the same trusted cache backend and separate target directories. Compare the
same check plan with and without `RUSTC_WRAPPER=sccache scripts/check.sh --cache-trial`.
The trial prints cumulative stats before and after. Record hit and miss
deltas, cold and warm wall times and storage cost. Use a dedicated runner
because the wrapper replaces the machine compiler slot wrapper. Keep sharing
disabled unless repeated real tasks show a net saving. No backend is configured
by the script.

Docs-only changes do not require runtime validation. Check relative links, CLI examples, default features, and the distinction between public releases and source-only functionality. CLI/configuration references are generated from code; do not create a competing hand-maintained full reference.

## Security

Use [SECURITY.md](SECURITY.md) for private reports. Permission policy, native plugins, and executed tools have distinct trust boundaries; describe them explicitly rather than claiming the agent is an OS sandbox.
