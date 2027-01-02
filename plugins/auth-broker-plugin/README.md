# Auth broker (single owner)

One sign-in, used by many machines. The broker serves two independent things:

* **Machine relay**: the owner's machines send ordinary API requests to the broker, which adds the
  real credential and forwards them. Tools such as Claude Code and Codex work unchanged.
* **Model gateway** (a subscription needs Linux): normalized text-and-tools model turns for admitted GitHub workflows.

It stores no provider credential. Bcode's host keeps custody and gives the relay only the
credentials the owner's configuration grants it, which the relay holds in memory.

`bcode broker up` sets a broker up for your machines, on this computer or elsewhere; see
[Your auth broker, anywhere](../broker-plugin/README.md). What follows is what it configures, and
how to run a broker in another way.

## Machine relay

Grant the broker each credential, and offer it to machines under the same name. A key comes from
the environment of the broker's Bcode, or with `file = "/path"` from a file that only its user can
read:

```toml
[plugins.config."bcode.auth-broker".credential_grants.openai]
env = "OPENAI_API_KEY"

[plugins.config."bcode.auth-broker".serve]
bind = "127.0.0.1:8080"
trusted_tls_ingress = false

[plugins.config."bcode.auth-broker".serve.relay]
origin = "https://broker.example"

[[plugins.config."bcode.auth-broker".serve.relay.owners]]
id = "laptop"
public_key = "<printed by `bcode auth-broker init` on the laptop>"

[[plugins.config."bcode.auth-broker".serve.relay.credentials]]
name = "openai"
base_url = "https://api.openai.com"
header = "bearer"      # or "api_key" for `x-api-key`, as Anthropic uses
```

With Bcode's daemon running (`bcode server run`), start it with
`bcode --request-timeout-secs 2592000 plugin call auth-broker/v1 serve --daemon`. The broker serves
only while that call is open, and the default timeout ends it after 15 seconds. The one given
here ends it after 30 days, so have a service manager start it again. `serve.audience` and `serve.allow`
are needed only for the model gateway. The client commands (`init`, `token`, `connect`,
`machines`) are described in the [client plugin](../auth-broker-provider-plugin/README.md).

The broker itself speaks plain HTTP. Put a proxy that ends TLS for `origin` in front of it, and never
expose its own port. If the proxy cannot reach it on a loopback address, `bind` another one and set
`trusted_tls_ingress = true`. There is a [ready-made setup for Fly.io](../../docs/auth-broker-fly.md).

### A ChatGPT plan

```text
bcode auth login chatgpt --profile plan
```

This is OpenAI's sign-in for open-source apps, separate from the Codex sign-in that Bcode's own
model turns use. Without a browser on the broker's host, approve on another computer and paste the
address it ends on. Grant and offer it like a key:

```toml
[plugins.config."bcode.auth-broker".credential_grants.chatgpt]
provider_id = "chatgpt"
owner_plugin_id = "bcode.openai-compatible"
auth_profile = "plan"
credential = "access_token"

[[plugins.config."bcode.auth-broker".serve.relay.credentials]]
name = "chatgpt"
base_url = "https://api.openai.com"
header = "bearer"
```

The plan's own limits apply, and OpenAI's: responses must stream and must not be stored. OpenAI
decides which uses it permits; ask before offering it to anyone but yourself. Claude subscriptions
are not offered, since Anthropic does not let other software hold their sign-ins. Use an API key.

### GitHub

Git and `gh` need a real token, so machines get one that lasts an hour. It comes from a
[GitHub App](https://github.com/settings/apps/new) of your own: give the app the permissions the
machines need, such as reading and writing contents, workflows and pull requests, install it on the
repositories they may reach, and create a private key.

```toml
[plugins.config."bcode.auth-broker".credential_grants.github]
env = "GITHUB_APP_KEY"      # the private key file's contents

[[plugins.config."bcode.auth-broker".serve.relay.github_apps]]
name = "github"
client_id = "Iv23..."
installation_id = 12345678  # the number ending the installation's settings address
# repositories = ["bcode"]              # narrower than the installation
# permissions = { contents = "write" }  # narrower than the app
```

A machine granted `github` pushes as the app, within what the repository's own rules allow it.
Commits keep whatever author Git is configured with.

### Other services, and limiting requests

Any HTTPS API that takes a bearer token or `x-api-key` can be offered. `routes` limits what
machines may ask of it: each entry is a method or `*`, a space, and a path below `base_url` in which
`*` stands for any one part. This lets a machine on boat.dev look at itself and change its own timer,
and nothing else:

```toml
[plugins.config."bcode.auth-broker".credential_grants.boat]
env = "BOAT_API_KEY"

[[plugins.config."bcode.auth-broker".serve.relay.credentials]]
name = "boat"
base_url = "https://boat.dev/api/v1"
header = "bearer"
routes = ["GET /sandboxes/{machine}", "PATCH /sandboxes/{machine}"]
```

`{machine}` stands for the name the machine is registered under. `bcode machine` registers each one
under its provider's identifier.

### Several keys for one API

Grant each key, and name them in the order of preference. `bcode broker sign-in NAME --as KEY` does this
for you.

```toml
[plugins.config."bcode.auth-broker".credential_grants.work]
env = "WORK_API_KEY"
[plugins.config."bcode.auth-broker".credential_grants.home]
env = "HOME_API_KEY"

[[plugins.config."bcode.auth-broker".serve.relay.credentials]]
name = "service"
base_url = "https://api.example"
header = "bearer"
keys = [{ name = "work", grant = "work" }, { name = "home", grant = "home" }]
strategy = "failover"  # or "round_robin"
switching = true       # false uses only the first

[[plugins.config."bcode.auth-broker".serve.relay.credentials.refusals]]
status = 402
equals = { "error.type" = "billing_error" }
meaning = "used_up"    # "key_ended", or "request" to pass it on
reason = "out of credit"
```

A refusal matches when everything that is given is so: `equals` for whole values and `begins` for how
texts begin, each by its place in the JSON answer. The first match counts. `ends = "next_month"` says
when a limit ends. A 401 that nothing matches means `key_ended`.

A machine can cause a 401 with a good key, so such a key rests only when another one then serves the same
request. The same goes for each refusal of a request that names a workspace in
`anthropic-workspace-id`, as the limit may be that workspace's. When every key rests, each is tried once.

The headers `origin`, `openai-organization` and `openai-project` are not passed on: the credential
decides whose account it is.

A request is repeated only after such a refusal, so the API did nothing for it. Other failures, such as
a lost connection, are never repeated. The broker holds each request until its answer begins, up to 64
MiB. A larger one gets the error 413 `request_too_large`, whether or not there are several keys.
Refusals over 64 KiB are passed on unread.

A key that rests is noted in `keys.json` beside the machine list, by name, with the reason that the
configuration gives and no part of the key.

### How it behaves

* **Machines.** The owner registers a machine's Ed25519 public key and the credentials it may use.
  The machine signs a statement of at most two minutes to get a 15-minute token, and repeats that
  to renew. A statement works once. Removing a machine also ends the broker tokens it holds, but a
  GitHub token it already got works until it expires, up to an hour later.
* **Owners** come only from configuration. They may administer machines and use every credential.
* **The machine list** holds names, public keys and grants, no secret. It is kept at
  `auth-broker/machines.json` in the state directory unless `relay.registry_file` names another
  absolute path. A damaged list stops the relay from starting and is left unchanged.
* **Credentials.** A key from the environment changes only when the broker's Bcode restarts. A key
  in a file or saved in an auth profile is read again after 20 minutes and as soon as the API refuses it. A
  sign-in that expires is renewed ahead of time by the host, once for everyone, and stored before
  it is used. Clients meeting an expired or refused credential share that renewal. A sign-in that
  needs the owner is checked again every minute, so fixing it needs no restart. With several keys, one
  that is missing rests like one that the API refuses, and one that cannot be read for the moment is
  passed over.
* **Usage.** The broker counts each machine's requests and tokens by UTC day, credential and model,
  from what the services report, and keeps two months in `usage.json` beside the machine list. It
  records no prompts, answers or keys. A daily token limit counts input and output but not cached
  input. It is checked before a request, so the request that passes it still completes. An answer cut
  off early counts only what the service had reported by then.
* **Requests** pass through unchanged except for authentication, cookies, forwarding headers and the
  offer to compress the answer.
  Responses stream. Redirects are not followed, paths cannot leave the API's prefix, and a request
  is repeated only when the API refused its credential, with the renewed one or
  [another key](#several-keys-for-one-api).

| Route | Who | |
| --- | --- | --- |
| `POST /v1/token` | machine or owner | exchange a signed statement for a token |
| `ANY /v1/relay/{credential}/{path}` | machine or owner | forward a request |
| `POST /v1/credentials/{credential}/token` | machine or owner | get a GitHub token |
| `POST /v1/credentials/{credential}/request` | machine | ask the owner for a credential |
| `GET /v1/credentials` | owner | names that can be granted |
| `GET /v1/machines` | owner | list machines |
| `PUT`, `DELETE /v1/machines/{id}` | owner | register or remove one |
| `PUT /v1/machines/{id}/credentials/{credential}` | owner | grant one more credential |
| `GET /v1/usage` | owner | requests and tokens by day |
| `GET /v1/keys` | owner | the keys by name, which is used, and why others rest |
| `POST /v1/feedback/reports`, `POST /v1/feedback/items/search`, `GET /v1/feedback/items/{id}` | machine (`feedback` grant) or owner | submit a report (server stamps machine name) and search/read redacted items when `serve.relay.feedback = true` |
| other `/v1/feedback/*` routes (including `/transcript`, `/status`, `/resolve`) | owner | manage feedback items, triage, and read saved session transcripts |

### Shared feedback store

Set `feedback = true` under `[plugins.config."bcode.auth-broker".serve.relay]` to mount the shared
feedback service on the relay (stored at `feedback.db` beside `relay.registry_file`, which defaults
to `auth-broker/feedback.db` in Bcode's state directory unless `feedback_db` names another absolute
path). Optional `feedback_max_new_per_session` and `feedback_max_new_per_day` override the default
caps on new items. If the feedback database cannot be opened (for example, due to an unsupported
schema version), the relay still starts for unrelated credentials while `/v1/feedback/*` fails
closed with `503`. Machines granted the `feedback` credential can report issues and search redacted
items, but cannot read other machines' transcripts or resolve/modify items. Removing a machine
revokes its access immediately while preserving its submitted reports and transcripts.

The rest of this document describes the model gateway.

## Server admission and launch

The server owns the retained operation store, binds the global `serve` invocation, generates its
correlation identity, reaps expired turns, cancels invocation-owned turns on exit/disconnect, and
awaits workers during daemon shutdown. Only the explicitly admitted plugin's `serve` operation
receives model-host routing. HTTP policy comes from trusted startup configuration, not the IPC
payload. Existing `bcode plugin call`/`invoke --daemon` boundaries keep the call open while serving.

```toml
[plugins.config."bcode.auth-broker".model_host]
allowed_plugin_id = "bcode.auth-broker"
model_profile = "broker"
supported_account_use = true
max_turns = 128
max_scope_seconds = 900

[plugins.config."bcode.auth-broker".model_host.custody]
provider_id = "openai"
directory = "/var/lib/bcode/broker-custody"
identity_file = "/run/credentials/bcode/age-identity"

[plugins.config."bcode.auth-broker".serve]
bind = "127.0.0.1:8080"
trusted_tls_ingress = false
audience = "https://broker.example/actions"
max_leases = 128
lease_seconds = 900

[[plugins.config."bcode.auth-broker".serve.allow]]
repository_id = "123456"
repository = "owner/repository"
workflow_ref = "owner/repository/.github/workflows/agent.yml@refs/heads/main"
git_ref = "refs/heads/main"
subject = "repo:owner/repository:ref:refs/heads/main"
```

The [example gateway configuration](../../deploy/auth-broker/broker.toml.example) also shows the
model and auth profiles this needs.

Launch using the selected executable/config/state root:

```text
bcode --request-timeout-secs 2592000 plugin call auth-broker/v1 serve --daemon
```

Missing/malformed admission disables the gateway rather than breaking unrelated daemon startup.
So does a second `model_host` table under another plugin, such as `bcode.recap`: only one may exist.
The fixed model profile must name an explicit provider/model/auth profile. Native materialization
continues for non-refresh API-key use when `custody` is omitted. Subscription remote rotation
requires retained custody: begin/commit callbacks bind the actual provider owner and the same
retained source used before dispatch. No unfenced fallback is permitted.

### Supported Linux service custody

The custody directory must already be initialized as `CredentialCustodyStorage` and hold the
explicit profile with its registered method's complete credential record. Configure the auth
profile's `settings.device_seal = "off"` explicitly for this age-only service path. The identity file must
contain one age secret identity and nothing else (remove the comment lines `age-keygen` writes),
be an absolute owner-only regular file (no final symlink), and
fit the bounded reader. Credentials must use sshenv, no auth pool, and explicit device-seal policy
`off`; existing device-sealed/native/passphrase factors fail closed. Fresh profile encryption keys
come from sshenv's cryptographic entropy source. Identity values are zeroizing host memory and
never enter wire contracts or broker-plugin config. The directory retains an exclusive owner.

**Enrollment:** normal `bcode auth login` writes a legacy vault, not this retained custody
directory. Initialize it with the explicit command, in an interactive terminal:

```text
bcode auth broker-setup initialize --provider openai --profile broker-owner \
  --directory /var/lib/bcode/broker-custody --identity-file /run/credentials/bcode/age-identity \
  --recipient <public age recipient>
```

The profile must already set `provider_id`, `owner_plugin_id`, a subscription sign-in `scheme`,
`backend = "sshenv"` and `settings.device_seal = "off"`. The command asks you to type `CONNECT`.
`bcode auth broker-setup reconnect` (stop the broker first; type `RECONNECT`) and `readiness` take
the same arguments without `--recipient`. This server does not migrate or create custody itself.

The server adapter uses centralized profile/target resolution and the existing provider-owned
start bridge. Provider refresh begin/commit remains on that provider bridge; the broker never
receives subscription access/refresh tokens. The operator connects the supported account once
through the existing provider authentication enrollment, then configures the fixed model profile.
Operator responsibility for permitted use does not imply that arbitrary accounts are supported.

## Local serve payload

The host builds this from the `serve` configuration above. A payload given to `plugin call` is ignored.

```json
{
  "invocation_id": "host-generated-correlation",
  "bind": "127.0.0.1:8080",
  "trusted_tls_ingress": false,
  "audience": "https://broker.example/actions",
  "allow": [{
    "repository_id": "123456",
    "repository": "owner/repository",
    "workflow_ref": "owner/repository/.github/workflows/agent.yml@refs/heads/main",
    "job_workflow_ref": null,
    "git_ref": "refs/heads/main",
    "subject": "repo:owner/repository:ref:refs/heads/main"
  }],
  "max_leases": 128,
  "lease_seconds": 900
}
```

Public binding requires `trusted_tls_ingress = true` and operator-provided TLS ingress. Do not
expose the plaintext listener directly. Ingress must also impose connection, header, request-rate
and idle time limits. Do not log Authorization headers, JWTs, lease exchange responses, bodies,
or provider material. There are no browser routes and no general platform/tenant management.

## Lease/run lifetime

The default lease TTL is 900 seconds; explicit values must be in `1..=900`. The host
also rejects scopes exceeding its configured maximum (at most 900 seconds). Configure
`max_scope_seconds` to match `lease_seconds`. There is no renewal, effect replay, or
credential fallback. Exchange returns `expires_at = min(exchange_time + lease_seconds,
verified GitHub JWT exp)`: JWT expiry can shorten even the default lease substantially.
The runner must reject a budget that exceeds the returned remaining lifetime minus ten
seconds **before starting model work**. A 600-second default run can therefore fail with
a short-lived JWT; an explicit 86400-second budget is unsupported in broker mode. Such
failure must not switch to API-key mode or replay tool effects. Obtain a fresh OIDC JWT
only before a new explicit run, never as automatic renewal of admitted work.

Expiry, invocation exit/disconnect and shutdown request cancellation and finish independently
of HTTP connectivity. Cancellation acknowledgement means a request was admitted, not that
remote work stopped. Finish acknowledgement requires observed successful cleanup; failed or
ambiguous cleanup remains capacity-accounted until restart.

## HTTP contract

* `POST /v1/leases`: Authorization `Bearer <GitHub Actions OIDC JWT>`. Returns
  `{ "lease": "opaque secret", "expires_at": 123 }`. Requires exact issuer, string audience,
  RS256 signature using the fixed GitHub JWKS endpoint, required time claims, and exact policy.
  Redirects/key URLs from JWTs are forbidden. Key caching/fetches and lease retention are bounded.
* Other calls use Authorization `Bearer <lease>`.
* `POST /v1/turns`: `{ "request_id": "stable-id", "messages": [{"role":"user","content":[{"type":"text","text":"hello"}]}],
  "tools": [], "tool_call_policy": {"choice":{"mode":"auto"}},
  "tool_schema_mode": null, "max_output_tokens": 1024 }` returns `{ "turn_id": "opaque-host-id" }`.
  `max_output_tokens` can be at most 16384 and is 4096 when omitted, or the model's limit if lower.
* `POST /v1/turns/{id}/poll`: `{ "after_sequence": 0 }` returns a bounded page of sequenced
  normalized events, `next_sequence`, and `terminal`.
* `POST /v1/turns/{id}/cancel` and `/finish`: no body; acknowledgement `{}`. Finish returns
  `cleanup_pending` until provider cancellation/cleanup completes; retry is safe.

Message roles and contents use normalized `ModelMessage`: text, assistant tool calls and matched
text tool results. Tool execution stays with the calling agent, not the broker. Definitions and
schemas are bounded, external schema references rejected, and tool selection/schema capabilities
must be guaranteed by both fixed model and provider. Images are unsupported. Unknown/private
message fields, model/profile/auth/environment/provider settings cannot cross the HTTP contract.
Output includes normalized tool-call events, text, usage and terminal events. Errors retain only
normalized category/retryability with a generic safe message; private metadata, reasoning,
continuation/context records and upstream diagnostics are excluded.

Start reserves the request identity before dispatch. Identical requests under the same lease
return the same turn ID; changed payloads conflict. Start acknowledgement means **reservation**,
not provider success. Poll reports normalized failure without upstream payloads. Ambiguous starts
are never repeated automatically; their reservation remains capacity-accounted until restart.

Cursors replay retained events; an evicted/future cursor returns `cursor_gap` (410), not an
incomplete successful stream. Retention is process-local: neither leases nor turns survive restart.
Expired scopes cannot read or mutate turns. Provider cancellation and finish run independently of
HTTP connectivity. Cleanup failures remain accounted rather than silently evicted. Target discovery,
start and lifecycle calls have host deadlines (30/60/30 seconds). A timed-out start remains ambiguous
and is never reissued. Configure bounded provider-native network timeouts too; dropping a host await
cannot prove remote work stopped. Shutdown waits for admitted lifecycle workers.

## Validation

Behavioral tests cover strict wire decoding, bearer ambiguity, exact workflow/repository claims,
algorithm rejection before key fetch, lease capacity/expiry/JWT shortening, host ownership/idempotency,
cursor gaps and terminal page draining. Direct host integration tests load the real bundled fake
provider and exercise normalized tool continuation, cancel/finish acknowledgement, invocation loss,
expiry, shutdown and failed-start reservation retention. These offline tests do not establish real
provider or GitHub deployment acceptance.
