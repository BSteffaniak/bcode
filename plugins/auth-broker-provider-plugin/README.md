# Auth broker client

## Using the owner's broker from a machine

```sh
# On the machine: make its identity. Prints the public key.
mkdir -p ~/.config/bcode
bcode auth-broker init --device ~/.config/bcode/broker-device.json \
  --broker-url https://broker.example --name build-1
# On an owner's device: let it use three credentials for a day.
bcode auth-broker machines --device ~/.config/bcode/broker-device.json \
  add build-1 --public-key <key> --allow anthropic --allow openai --allow github \
  --expires-in-secs 86400
# On the machine: point Claude Code, Codex and Git at the broker.
bcode auth-broker connect --device ~/.config/bcode/broker-device.json \
  --claude anthropic --codex openai --github github
```

After `connect`, Claude Code and Codex use the broker whether Bcode or the user starts them. It
writes each tool's own settings file, naming the broker and `bcode auth-broker token` as the
command that supplies a short-lived token. A tool keeps the settings it already has, and `connect` writes neither Claude Code's nor Codex's file when one of them conflicts. Git is set up after them, so a conflict there leaves those files written.
A later `connect` to a broker at another address replaces what an earlier one wrote.

A broker at `http://127.0.0.1:PORT` may be brought there from elsewhere, as
[`bcode broker`](../broker-plugin/README.md) does. While the port is held and nothing answers, the
commands that get a token wait for it, for up to 10 minutes.

`--github` makes Git ask the broker for a GitHub token whenever it reaches `https://github.com`.
For `gh`, pass one along:

```sh
GH_TOKEN=$(bcode auth-broker service-token --device ~/.config/bcode/broker-device.json \
  --credential github) gh pr list
```

A machine that needs more asks with `bcode auth-broker request --device … <credential>`. The owner
sees that in `machines list` and agrees with `machines allow <name> <credential>`, which takes effect
at once. `machines add --daily-tokens N` stops a machine's requests for the rest of the UTC day once
it has used that many tokens. `bcode auth-broker usage --device …` shows the owner what each machine
used, by day and model.

`machines list` and `machines remove <name>` complete the owner's commands. An owner's device is
made with `init` too; its public key goes in the [broker's configuration](../auth-broker-plugin/README.md#machine-relay), in an owner entry whose `id` is the `--name` given to `init`.

The identity file holds the device's private key and is readable only by its user. Anyone who
copies it is that machine until the owner removes it. Brokers must use HTTPS except on `127.0.0.1`.
None of these commands needs a daemon.

## GitHub OIDC bootstrap (version one)

```sh
bcode --no-credential-discovery --json-errors auth-broker prepare \
  --directory /private/runner/scratch --broker-url https://broker.example \
  --audience bcode --timeout-secs 600
```

To use the result, run Bcode with `--config-only /private/runner/scratch/broker.toml --profile github-broker`.
`bcode run` also requires `--state-root`, an absolute path that does not exist yet.

`cli_registration()` contributes this local-only CLI without a daemon.
The plugin also serves `auth-broker-setup/v1` (declared in
`bpdl/auth-broker-setup.bpdl`), operation `prepare`, with
`prepare-request { directory, broker_url, audience, timeout_secs }` and
`prepare-response { profile }`. Unknown request fields fail closed. Both entry
points share the Rust implementation. OIDC request URL/token
(`ACTIONS_ID_TOKEN_REQUEST_URL`, `ACTIONS_ID_TOKEN_REQUEST_TOKEN`) are environment-only;
credentials are never arguments, service payloads, config values or output.
GitHub sets these two variables only in a job with the `id-token: write` permission.

The exchange uses bounded HTTPS requests without redirects or automatic retry.
Returned lifetime cannot exceed 900 seconds; execution must fit actual remaining
lease minus ten seconds. The `run-bcode` Action's 600-second default requires at least 610 seconds.
Too-long budgets return `execution_budget_exceeds_lease` before model start.
The broker owns JWT verification, configured TTL and expiry reaping. There is no
renewal or effect replay.

An existing canonical absolute owner-only directory is required, outside
`GITHUB_WORKSPACE` when present. Descriptor-relative exclusive 0600 creation writes
`broker-token`, `broker-expiry`, and typed TOML `broker.toml`. Failure rollback
removes only files created by the invocation. Existing files are never overwritten.
Settings `broker_lease_file` and `broker_expiry_file` must appear together; mixing
these with context lease environment values fails closed. The Action does not
export the lease into tool subprocess environments and removes these three files
on exit. Same-user trusted tools can still read files: this is not a sandbox.
Direct mode remains separate and keeps its 86400-second maximum.

Rust behavioral tests cover endpoint/credential/response bounds, redirects, lease
budget edges, TOML roundtrip, exclusive private files and narrow collision rollback.
`.github/actions/run-bcode/test.sh` covers Action wiring and environment/cleanup
using a mock binary. These tests are not evidence of live OIDC/provider acceptance.


`bcode.auth-broker-provider` implements actual normalized start/poll/cancel/finish HTTP
operations over the admitted broker gateway. The `bcode` package bundles it with its feature
`static-bundled-auth-broker-provider-plugin`, which `distribution` includes.

Configure an explicit model profile:

```toml
[model.profiles.github-broker]
provider_plugin_id = "bcode.auth-broker-provider"
model_id = "broker-scoped"
[model.profiles.github-broker.settings]
broker_url = "https://broker.example"
```

Supply `BCODE_AUTH_BROKER_TOKEN` (opaque short-lived lease) and
`BCODE_AUTH_BROKER_EXPIRES_AT` (UNIX seconds) in the private invocation/process environment.
No subscription tokens, upstream model IDs, auth profile, API key or pool are accepted.
The remote model is selected by trusted broker admission, not by callers.

The client supports normalized text, bounded tool definitions, tool-choice/schema policy,
assistant tool calls and text-only tool results. Broker admission owns the upstream model;
the gateway independently negotiates requested tool capabilities and rejects unsupported
models/policy before start. Tool execution remains on the local Bcode client under its
ordinary permissions, never on the broker. Images, reasoning, provider extensions,
structured output and model-managed context remain unsupported, as are `temperature`,
`top_p` and stop sequences. This is source-level
contract integration, not proof of a live coding-agent/provider deployment.

HTTPS origins only; no redirects or URL credentials. Responses are bounded to 1 MiB, and the
request that starts a turn to 192 KiB, 128 tools and 128 messages including the system prompt; connection timeout is 10 seconds, total exchange timeout 30 seconds, and local turn
retention is limited to 64. There is no automatic start retry after an ambiguous
failure (a lost answer, a timeout or a 5xx answer), and the same turn is refused until the lease expires. A start that
the broker refused (4xx) or that never reached it can be repeated. Poll validates cursor order and accepts only normalized text/tool, usage and terminal events;
provider-private/error payloads are not surfaced. Cancel/finish target the returned opaque
turn identity under the same lease. Finish rejection leaves local state, and only plugin deactivation retries it.
Lease expiry rejects further requests; the broker owns expiry cancellation/reaping.
Poll failures attempt explicit finish; unverified cleanup is surfaced and retains local
identity for retry. State locks are released before network operations; reservations bound
concurrent starts.
Errors and `Debug` never expose bearer tokens, response bodies or upstream auth.

Offline tests cover HTTPS/lease rejection, secret-safe Debug, route confinement, cursor
validation, private event rejection, text/tool delivery, tool-result continuation and uncertain cleanup retention. Offline tests include a bounded loopback HTTP mock exercising start -> tool poll ->
string tool-result continuation -> rejected finish -> verified retry on deactivation, and, separately, cancellation.
Every captured start body is decoded and semantically validated by the shared gateway
contract. A regression test rejects object-valued tool output, and a malformed poll test
requires cleanup uncertainty to surface while preserving retry identity. Loopback
HTTP is constructed only inside the test module; production configuration still requires HTTPS.
These tests do not establish live provider support, deployment, external ingress or
GitHub workflow acceptance.
