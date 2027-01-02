# brouter

`brouter` is a local, OpenAI-compatible LLM router service. It sits between
clients and model providers, then chooses a provider/model for each request based
on prompt intent, required capabilities, session context, cost, latency, and
routing policy.

The initial implementation is Rust-first and follows the workspace/package
patterns used by the sibling projects in this checkout.

The crate in this directory, `brouter_router`, is only the routing engine and
makes no provider calls. Build one with `Router::new(models, objective)` and call
`route_chat(&request, is_first_message)` to get a `RoutingDecision`. The service
described below is run through `brouter_cli`.

## Goals

- Provide a local OpenAI-compatible API surface.
- Route `auto` model requests to configured real models.
- Keep routing decisions explainable and deterministic by default.
- Support local providers such as Ollama and OpenAI-compatible servers.
- Leave room for an optional local LLM classifier without making it mandatory.

## Current endpoints

- `GET /health`
- `GET /metrics`
- `GET /v1/models`
- `POST /v1/chat/completions`
- `POST /v1/embeddings`
- `POST /v1/brouter/route/explain`
- `GET /v1/brouter/usage`
- `GET /v1/brouter/usage/summary`
- `GET /v1/brouter/sessions`
- `GET /v1/brouter/sessions/{session_id}`
- `GET /v1/brouter/sessions/{session_id}/events`
- `GET /v1/brouter/events/{event_id}`
- `GET /v1/brouter/introspection`
- `POST /v1/brouter/introspection/refresh`
- `GET /v1/brouter/status`

`/v1/chat/completions` supports non-streaming and streaming OpenAI-compatible
upstreams, provider timeouts, fallback attempts for retryable failures and for
requests a provider cannot express (status 400 if no candidate can), provider
cooldowns after repeated failures, Anthropic and Responses API non-streaming and streaming
[conversion](provider/README.md#translation), OpenAI-compatible embeddings forwarding, configurable scoring/routing rules, named routing profiles with allow/deny policy, context-window safety for session-aware model switching, cached live provider/account introspection with periodic and manual refresh, quota-aware dynamic policy, virtual service-tier/reasoning route variants for supported providers, a configurable [LLM judge](#llm-judge) for close routing decisions, generic model/provider route attributes, and SQLite telemetry via
`switchy_database`. Successful chat responses include brouter headers such as
`x-brouter-request-id`, `x-brouter-event-id`, `x-brouter-selected-model`,
`x-brouter-provider`, `x-brouter-service-tier`, `x-brouter-reasoning-effort`,
`x-brouter-context-window`, `x-brouter-context-tokens`,
`x-brouter-context-percent`, `x-brouter-resource-pools`,
`x-brouter-attributes`, and `x-brouter-display-badges`. `/v1/models` includes
OpenRouter-compatible `context_length`/`top_provider.context_length` metadata;
`brouter/auto` advertises the largest currently routeable context window, while
response headers report the exact selected model's runtime window.
`/v1/brouter/usage` supports `session_id`, `model`,
`success`, `since_ms`, and `until_ms` query filters. Session event APIs and
`brouter sessions timeline` expose route decisions, top candidates, judge
rationales, selected request controls, and provider attempts. Clients can send
`metadata.brouter_preference` (`stronger`, `faster`, `cheaper`, `slower`,
`local`, `conserve_quota`, or `balanced`) to correct auto routing without naming
a specific model. `/v1/brouter/introspection` shows live/cache provider resource data and
`/v1/brouter/status` summarizes active defaults. `/metrics` exposes basic
Prometheus text metrics from telemetry events.

## Development

Use a normal Rust toolchain for builds and tests, and Clippier for formatting
changed files from the repository root. Nix is optional.

```sh
clippier fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

## Build and run

Run the commands below from `packages/router`.

Start with no config if you have a supported provider environment variable: `OPENROUTER_API_KEY`, `OPENAI_API_KEY`, or `ANTHROPIC_API_KEY`:

```sh
cargo run -p brouter_cli -- serve
```

With `OPENAI_API_KEY`, brouter translates chat requests to the OpenAI Responses API.
Other OpenAI-compatible hosts default to Chat Completions. Override the upstream protocol
with [`wire_api`](provider/README.md#provider-kinds) on the provider.

`OLLAMA_HOST` and `DEEPSEEK_API_KEY` also add providers, but you
must configure their models, because brouter routes only to models with a known
context window.

Or copy the example config, edit providers/models for your environment, then start
brouter:

```sh
cp brouter.example.toml brouter.toml
cargo run -p brouter_cli -- serve --config brouter.toml
```

The `capabilities` and prices that you configure for a model replace what the
provider reports about it. That holds for a price of 0 too, which switches off cost
limits for the model. brouter warns if it replaces a known price.

brouter also sends `reasoning_effort` with chat requests that do not set it, and
`service_tier` for models with a `latency_class` attribute. OpenAI's API gets
`default` instead of `standard`, as it calls that tier. If an
OpenAI-compatible provider rejects these fields, remove them:

```toml
[providers.openai.controls]
omit_request_fields = ["reasoning_effort", "service_tier"]
```

For a release binary:

```sh
cargo build --release -p brouter_cli
../../target/release/brouter serve --config brouter.toml
```

brouter reads the config file that `--config` names, or else `$BROUTER_CONFIG`. If
that file does not exist, brouter stops with an error. If neither is set, it reads
`$XDG_CONFIG_HOME/brouter/brouter.toml` (or `~/.config/brouter/brouter.toml`), or
else `./brouter.toml`. `serve --port <port>` (`-p`) overrides the configured port.

Unless configured otherwise, the telemetry database (`brouter.db`), log file
(`brouter.log`), and introspection cache (`introspection.json`) are stored in
`router/` under the Bcode state directory: `$BCODE_STATE_DIR`, else
`$XDG_STATE_HOME/bcode`, else `~/.local/state/bcode`. Set `BROUTER_LOG_FILE` to
another path, or to `off` to log to standard error. The example config sets
`database_path = "brouter.db"`, which puts the database in the working directory.

Then point an OpenAI-compatible client at:

```text
http://127.0.0.1:8080/v1
```

## Config validation

```sh
cargo run -p brouter_cli -- check-config --config brouter.toml
cargo run -p brouter_cli -- check-config --strict --json --config brouter.toml
cargo run -p brouter_cli -- doctor --config brouter.toml
```

`check-config` (or `validate`) reports what `serve` reports at the start. These
are errors: unknown settings, unknown objectives, intents, presets and
capabilities in rules and selectors, models of an unknown provider, selectors
without a condition, and numbers
that make no sense. An unknown setting is reported alone, the others are listed
at once. These are warnings: settings
without effect, other references to unknown models and providers, missing environment
variables, models without a context window or with only one known price, and
similar. `--strict` turns warnings into a non-zero exit. `doctor` also asks every
provider for its models, or for the usage of a ChatGPT/Codex login, with the
credentials that requests use. It names the reason if one fails, and says so if a
provider does not tell whether it accepts them. Most of the
configuration schema is documented in `docs/config.md`;
`config/models/src/lib.rs` defines all of it.

## Credentials and route explanation

Provider API keys can come from environment variables or from brouter's sshenv
vault (default `~/.local/state/brouter/auth/vault`, or `$BROUTER_AUTH_VAULT`):

```sh
brouter auth openai-codex login   # add --headless for device-code login
brouter auth openrouter login
brouter auth opencode-zen login
brouter auth openaicom login
```

To use a stored API key, set `api_key_env` and `auth_profile` on the provider.
The environment variable takes precedence when it is set.
`api_key_env` must match the name the login stored:

| Login | Default `auth_profile` | `api_key_env` |
| --- | --- | --- |
| `openrouter` | `openrouter` | `OPENROUTER_API_KEY` |
| `opencode-zen` | `opencode-zen` | `OPENCODE_API_KEY` |
| `openaicom` | `openai` | `OPENAI_API_KEY` |

An `openai-codex` provider needs
`kind = "openai-codex"` and `auth_profile = "openai-max"` (the login's default),
but no `api_key_env`.

To see how a prompt would be routed:

```sh
brouter route --config brouter.toml "debug this Rust compile error"
```

This decides as a server just started with this config does, with profiles, live
provider data and the judge. `--profile <name>` and `--objective <name>` change
the defaults, and `--first-message=false` treats the prompt as a later one of its
session. `POST /v1/brouter/route/explain` explains a full request on a running
server. Explaining records nothing and does not count as a message of a session,
but a judge that it asks is charged to the session budget until the server stops.

## LLM judge

An LLM can decide between the best candidates when the best two scores are less
than 5 points apart, or when a matched rule has `llm_judge = true`. This is off by
default, as it sends prompts to the judge. To choose the judge and its limits:

```toml
[router.llm_judge]
model = "cheap_cloud"
timeout_ms = 120000
trigger = { score_gap_threshold = 5.0 }
shortlist = { size = 5 }
budget = { max_estimated_cost = 0.01 }
```

What is left out keeps its default; see the [config schema](docs/config.md). Set
`default_judge = true` in `[router]` instead to let the cheapest chat model with
known prices judge.

The judge reads the latest user message, of which the middle is left out if it is
long, and chooses only from the candidates it is shown. The configured judge need
not be in the model group that a request asks for, or have the attributes that a
rule requires. It is passed over if the profile does not allow it, if the route is
local-only and the judge is not, or if its account cannot be used.

The configured judge has `timeout_ms` to answer, by default 2 minutes, as a local
model may have to load first. If it fails or gives no usable answer, up to two
others are asked: models with known prices that may also answer the request. They
and the default judge have at most 10 seconds each. A provider whose judge hangs or
has trouble is not asked to judge for `provider_cooldown_ms`; it still answers
requests. Without a usable answer the best scored candidate stays, and the error is
recorded.

Each attempt is recorded with its estimated cost, which counts towards
`max_session_estimated_cost`. If the session could not pay the judge and then the
best scored candidate, the judge is skipped.

## Session routing timeline

```sh
brouter sessions --config brouter.toml list
brouter sessions --config brouter.toml show <session-id>
brouter sessions --config brouter.toml timeline <session-id> --last 20
brouter sessions --config brouter.toml event <event-id> --json
```

The timeline reads the configured telemetry SQLite database and shows why each
request chose its model, service tier, reasoning effort, judge result, and
provider attempts. Only requests that carry a session ID appear; clients send it
in the `x-brouter-session` header or as `metadata.session_id`.

## Common setups

Local Ollama-only:

```toml
[providers.ollama]
kind = "open-ai-compatible"
base_url = "http://localhost:11434/v1"
timeout_ms = 60000

[models.local]
provider = "ollama"
model = "qwen2.5-coder:7b"
context_window = 32768
capabilities = ["chat", "code", "local", "tools"]
```

Unset the API key variables named in [Build and run](#build-and-run) first.
brouter adds a provider for each one that is set, even with a config file, and
could then send prompts to paid cloud models.

A request is rejected when no model has every capability it needs. Add `tools`,
`json` (for `response_format`), or `reasoning` (for prompts detected as
high-reasoning, such as planning or math) if the model should handle those.

OpenAI plus local fallback/private routing. Add the `ollama` provider from above
and the `fast_local`, `cheap_cloud`, and `strong_cloud` models from
`brouter.example.toml`:

```toml
[router]
default_objective = "balanced"
provider_failure_threshold = 3
provider_cooldown_ms = 30000
# Optional global per-request/session budgets using router cost estimates.
# max_estimated_cost = 0.05
# max_session_estimated_cost = 1.00

[router.aliases]
fast = "fast_local"
strong = "strong_cloud"

[router.groups]
cloud = ["cheap_cloud", "strong_cloud"]

[[router.rules]]
name = "private-local"
when_contains = ["secret", "private key", "credentials"]
objective = "local_only"
require_capabilities = ["local"]

[providers.openai]
kind = "open-ai-compatible"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
timeout_ms = 60000
# Optional provider-level per-request budget.
# max_estimated_cost = 0.05
```

Each request carries the whole conversation. A rule that has `when_contains` and
requires a local model, like this one, therefore applies as soon as any message in the
request matches, so follow-ups stay local too. That includes assistant messages, tool
results and the arguments of tool calls, but not the system prompt at the start. The
judge and fallbacks after errors keep to the same models.

If no local model can answer, the request is rejected, and the error names the rule and
the message. This happens when the conversation outgrows the context window, or when the
client sends tools and the local model lacks the `tools` capability.

Other rules check only the latest user message. Set `whole_conversation` to `true` or
`false` on a rule to choose.

If the client shortens the conversation and the words are gone, brouter remembers the
match only by session ID, which the client sends in the `x-brouter-session` header or as
`metadata.session_id`. The rule then applies to all later requests of the session. After
a restart, brouter knows it from the recorded route decisions, unless telemetry or its
events are disabled. Without a session ID, the rule no longer matches.

Rules apply to chat completions only. `POST /v1/embeddings` sends its input to the
requested embeddings model, or to the first one, whatever the input says.

The decision that `POST /v1/brouter/route/explain` returns, and the recorded one, name
the first message that each rule matched in `features.matched_messages`, by its index
and role and without its text. Rules that apply only because of an earlier match in the
session are in `features.session_rules`.

Embeddings model:

```toml
[models.embedding_cloud]
provider = "openai"
model = "text-embedding-3-small"
context_window = 8192
input_cost_per_million = 0.02
capabilities = ["embeddings"]
```

Optional local server auth:

```toml
[server]
api_key_env = "BROUTER_API_KEY"
```

Authenticated requests must include either `Authorization: Bearer $BROUTER_API_KEY`
or `x-api-key: $BROUTER_API_KEY`.

For structured logs, set:

```sh
BROUTER_LOG_FORMAT=json RUST_LOG=info brouter serve --config brouter.toml
```

`RUST_LOG=trace` also logs full chat request bodies, including prompts.

## Service example

A typical Linux deployment can keep declarative config in `/etc/brouter` and
state in `/var/lib/brouter`. Point the state paths there in `brouter.toml`:

```toml
[telemetry]
database_path = "/var/lib/brouter/brouter.db"

[router.metadata]
cache_path = "/var/lib/brouter/introspection.json"
```

Then run it with a unit such as:

```ini
[Unit]
Description=brouter local LLM router
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/brouter serve --config /etc/brouter/brouter.toml
EnvironmentFile=-/etc/brouter/brouter.env
Environment=BROUTER_LOG_FILE=off
Restart=on-failure
StateDirectory=brouter
DynamicUser=yes

[Install]
WantedBy=multi-user.target
```

## Nix usage

Nix is not required for building or running brouter. The repository's flake
provides only a development shell. The shell does not include Clippier, so install
it separately.

For development with Nix, prefix the development commands with `nix develop -c`:

```sh
nix develop -c clippier fmt
nix develop -c cargo clippy --all-targets -- -D warnings
nix develop -c cargo test
nix develop -c cargo run -p brouter_cli -- check-config --strict --config brouter.toml
nix develop -c cargo run -p brouter_cli -- doctor --config brouter.toml
```
