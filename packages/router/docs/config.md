# brouter config schema

`brouter` uses one TOML file.

An unknown key is an error. So are unknown names of objectives, intents, presets, and of capabilities in rules and selectors, and numbers that make no sense, such as a negative budget. So is a model whose `provider` is unknown. Settings without effect and other references to unknown models or providers are warnings. `brouter validate` and `brouter serve` report the same.

The file is the one named by `--config` or else by `$BROUTER_CONFIG`; if a file named in one of these ways does not exist, that is an error. Otherwise brouter reads `$XDG_CONFIG_HOME/brouter/brouter.toml` (or `~/.config/brouter/brouter.toml`) or, if there is none, `./brouter.toml`.

## `[server]`

- `host` string, default `"127.0.0.1"`
- `port` integer, default `8080`
- `api_key_env` optional string; enables local API key auth from this environment variable
- `max_request_body_bytes` integer, default `67108864`; set to `0` to disable the brouter request body limit. This guards buffered JSON parsing memory use and is separate from model context limits.
- `cors_allowed_origins` array of strings; use `["*"]` for permissive local-browser access

## `[router]`

- `default_objective`: `balanced`, `cheapest`, `fastest`, `strongest`, `local_only`
- `default_profile` optional profile name used by `brouter/auto`
- `provider_failure_threshold` integer
- `provider_cooldown_ms` integer, default `30000`; how long a failing provider is skipped, and how long no judge is asked at a provider whose judge failed
- `max_estimated_cost` optional float; global per-request budget. The lowest of the global, provider and model budgets applies. A request that no model can serve within its budget gets status 429.
- `default_judge` boolean, default `false`; without `[router.llm_judge]`, let the cheapest chat model with known prices judge close cases. It gets the prompt.
- `max_session_estimated_cost` optional float; per-session budget using `x-brouter-session` or `metadata.session_id`. The attempts of the judge count.
- `metadata` live metadata/cache policy
- `dynamic_policy` generic account/quota policy thresholds
- `debug_headers` boolean, default `false`; has no effect yet
- `classifier` optional table with `provider` and `model`, which are both required in it; has no effect yet, as no classifier is called
- `aliases` map of alias model IDs to configured model IDs
- `groups` map of group names to model ID arrays; clients can request `group:<name>`. An unknown group gets status 400.

Profiles can be selected with `model = "profile:<name>"`, `x-brouter-profile`, or request metadata `brouter_profile`. Profile allow rules are hard allowlists. Hard deny rules exclude candidates; soft deny rules apply a scoring penalty.

## `[router.metadata]`

- `strict` boolean, default `false`; has no effect yet
- `max_age_ms` integer, default `86400000`
- `refresh_on_startup` boolean, default `true`; fetch enabled provider introspection before building routeable models
- `refresh_interval_ms` integer, default `300000`; periodically refresh live/cache introspection while the server is running. Set `0` to disable background refresh.
- `refresh_before_expensive_route` boolean, default `true`; refresh stale runtime metadata before routing when data is older than `max_age_ms`.
- `allow_stale_on_provider_error` boolean, default `true`; reuse cached snapshots when a live refresh fails
- `allow_fallback_catalog` boolean, default `true`; add the models of the [built-in catalog](#built-in-fallback-catalog) that belong to configured providers. `false` stops only that: configured models still get missing metadata from the catalog.
- `cache_path` optional path; defaults to `~/.local/state/bcode/router/introspection.json` when introspection is enabled

## `[router.dynamic_policy]`

Generic account/resource policy applied to introspected resource pools:

- `low_remaining_ratio` float, default `0.25`
- `critical_remaining_ratio` float, default `0.05`
- `low_remaining_penalty` float, default `30.0`
- `exclude_when_exhausted` boolean, default `true`
- `disable_attributes_when_low` map of attribute names to the values that are not used while a pool is low, default `{ latency_class = "priority", reasoning_effort = "high" }`. A name that is not set keeps its default.

A provider whose account is disabled is always excluded. Pools count until they expire.

## `[router.llm_judge]`

An LLM that decides between the best candidates; see the [README](../README.md#llm-judge).

- `model` string; model ID of the judge. It need not be in the model group of a request. If it fails or may not get the prompt, other chat models with known prices judge that may also answer the request.
- `provider` optional string; provider whose models are tried next, by default that of `model`
- `system_prompt` optional string
- `timeout_ms` integer, default `120000`; longest time that `model` may take. The default leaves a local model time to load. A shorter `timeout_ms` of its provider ends the attempt before. Judges that brouter picks, which are the default judge and those asked after `model` failed, have 10 seconds, or `timeout_ms` if that is shorter. Give a slow local judge more time if no other model shall judge instead.
- `trigger.score_gap_threshold` float, default `5.0`; ask when the best two scores on the shortlist are closer than this
- `trigger.rule_triggered` boolean, default `true`; also ask when a matched rule has `llm_judge = true`
- `shortlist.size` integer, default `5`; most candidates the judge is shown
- `shortlist.min_score` optional float; lowest score of a candidate on the shortlist
- `shortlist.deny` array of candidate selectors to keep off the shortlist. The judge is not asked if that hits the best scored candidate.
- `output.structured` boolean, default `true`; ask for JSON
- `output.max_tokens` integer, default `4096`
- `output.temperature` float, default `0.3`; not sent if it is `0`
- `budget.max_estimated_cost` optional float; limit for one judgement, including answers that could not be used or came too late

## `[router.context]`

- `safety_margin_ratio` float, default `0.15`; added to the estimated input plus output context requirement
- `preserve_session_context_floor` boolean, default `true`; keeps later requests in a session from falling back below the highest context requirement seen. After a restart, that is restored from the telemetry database, unless telemetry is disabled
- `allow_context_downgrade` boolean, default `false`; when true, session high-water context does not block smaller models if the current request fits

## `[router.context_reporting]`

- `mode` string, default `"headers"`; `"headers"` adds the `x-brouter-context-*` and `x-brouter-session*` headers to responses and `"compat"` leaves them out. `"envelope"` and `"rewrite_usage"` are reserved and work like `"headers"`.

## `[router.streaming]`

- `context_usage_observer` boolean, default `true`; read the token usage in streamed responses. A stream that reports none gets a chunk with an estimate before its `[DONE]`.
- `request_usage` boolean, default `true`; has no effect yet. To not ask an OpenAI-compatible provider for usage, add `stream_options` to its `controls.omit_request_fields`.
- `usage_buffer_limit_bytes` integer, default `65536`; longest line of a stream that is read for usage. Longer ones are passed on unread.

## `[router.profiles.<name>]`

- `objective` optional routing objective override
- `context` optional profile-specific context policy with the same fields as `[router.context]`
- `allow` array of candidate selectors
- `deny` array of candidate deny rules

Candidate selectors support:

- `models` array of model IDs
- `upstream_models` array of model names as the provider knows them
- `providers` array of provider IDs
- `capabilities` array
- `attributes` map of required model attributes

At least one condition is needed.

Deny rules use the same selector fields plus:

- `reason` string shown in route explanations
- `hard` boolean, default `true`; `false` keeps the candidate but penalizes its score
- `penalty` optional float for soft deny rules

Example:

```toml
[router]
default_profile = "conserve_openai"

[[router.profiles.conserve_openai.deny]]
attributes = { latency_class = "priority" }
reason = "priority lane disabled while quota is low"
hard = true

[[router.profiles.conserve_openai.deny]]
providers = ["openai"]
reason = "prefer free/local models before OpenAI"
hard = false
penalty = 25.0
```

## `[[router.rules]]`

- `name` string
- `when_contains` array of substrings, of which the message must contain one, ignoring case
- `intent` optional string; detected from the message
- `whole_conversation` optional boolean. If `false`, the rule checks only the text of the latest user message. If `true`, it applies as soon as any one message in the request meets all its conditions. That covers user and assistant messages, tool results, tool call arguments, text documents, refusals and reasoning, and system and developer messages except those at the start. It then keeps applying to the session, if the client sends a session ID. The default is `true` for a rule that has `when_contains` and either the objective `local_only` or `local` in `require_capabilities`, and `false` for others. If the latest user message has no text, all messages together are checked too.
- `objective` optional routing objective; the last matching rule that has one wins. In a rule with `when_contains` or `intent`, `local_only` excludes other models even if a later rule, a profile or a preference sets another objective.
- `prefer_capabilities` array
- `require_capabilities` array
- `prefer_attributes` map of attribute names to preferred values
- `require_attributes` map of attribute names to required values
- `llm_judge` boolean, default `false`; ask the judge when the rule matches

## `[router.scoring]`

All fields are optional floats:

- `quality_weight`
- `balanced_cost_weight`
- `cheapest_cost_weight`
- `local_bonus`
- `strongest_quality_weight`
- `first_message_reasoning_bonus`
- `code_bonus`
- `reasoning_bonus`
- `policy_penalty`

## `[telemetry]`

- `disabled` boolean, default `false`
- `database_path` optional path; a leading `~/` is expanded; defaults to `~/.local/state/bcode/router/brouter.db` unless telemetry is disabled

## `[telemetry.events]`

Session routing events are enabled by default and stored in the telemetry DB.
They power `brouter sessions timeline`, `/v1/brouter/sessions/*`, and client
integrations.

- `disabled` boolean, default `false`
- `include_prompt` boolean, default `false`; allows a preview of the prompt. The rationale of the judge is recorded in any case and may reflect the prompt.
- `prompt_preview_chars` integer, default `0`; length of the recorded prompt preview, which also needs `include_prompt`
- `candidate_limit` integer, default `8`; number of scored candidates stored per route decision
- `include_excluded_candidates` boolean, default `true`
- `include_judge_prompt` boolean, default `false`; has no effect yet

Clients can apply relative routing corrections without selecting a concrete
model by sending request metadata:

```json
{
  "metadata": {
    "session_id": "pi-abc123",
    "brouter_client": "pi",
    "brouter_preference": "stronger"
  }
}
```

Supported preferences are `balanced`, `stronger`, `faster`, `cheaper`,
`slower`, `local`, and `conserve_quota`.

## Provider presets and zero-config startup

`brouter serve` can start without `brouter.toml`. It auto-detects providers from environment variables:

- `OPENROUTER_API_KEY` -> OpenRouter preset
- `OPENAI_API_KEY` -> OpenAI preset
- `ANTHROPIC_API_KEY` -> Anthropic preset
- `OLLAMA_HOST` -> Ollama OpenAI-compatible preset. The value is one that Ollama takes, such as `127.0.0.1:11434` or `http://box:11434`.
- `DEEPSEEK_API_KEY` -> DeepSeek preset

Auto-detected providers enable startup catalog introspection and discovered models. Provider presets can also be used explicitly:

```toml
[providers.openrouter]
preset = "openrouter"
```

Built-in profiles available without config: `balanced`, `cheap`, `fast`, `strong`, `local`, and `conserve_quota`.

## `[providers.<id>]`

- `kind`: `open-ai-compatible`, `anthropic`, or `openai-codex`; defaults to that of the preset, else to `open-ai-compatible`. A `kind` that is set always applies.
- `preset`: optional provider preset: `openrouter`, `openai`, `anthropic`, `ollama`, or `deepseek`. It fills in what is not set. Without it, a provider with one of these IDs gets that preset, unless `kind` is set to another kind than the preset has.
- `base_url` optional string; required for OpenAI-compatible providers
- `wire_api` selects the upstream chat endpoint for `open-ai-compatible` providers. The default is `"responses"` on `api.openai.com` and `"chat-completions"` on other hosts. Responses requires streaming support even for buffered client requests.
- `api_key_env` optional string; environment variable with the API key. If that is not set or empty, the key of this name in `auth_profile` is used. If it is empty and there is no `auth_profile`, requests are sent without a key.
- `timeout_ms` optional integer; for streamed chat responses it limits only the wait for the response to start
- `max_estimated_cost` optional float; provider-level per-request budget
- `auth_backend` optional string; only `sshenv` is supported
- `auth_profile` optional string; sshenv profile containing ChatGPT/Codex tokens or the key that `api_key_env` names
- `auth_vault_path` optional string; sshenv vault path. If omitted, brouter uses `$BROUTER_AUTH_VAULT` or `~/.local/state/brouter/auth/vault`.
- `introspection` optional live introspection settings
- `controls` optional declarative provider controls. This is the preferred source of truth for virtual route variants and provider-specific request fields.
- `controls.omit_request_fields` removes request fields before sending. For `anthropic`, `openai-codex` and the Responses API it also accepts requests that would otherwise get status 400 because the provider has no equivalent, such as `stop` for `openai-codex`; see the [provider README](../provider/README.md#translation).
- Legacy top-level `virtual_variants`, `attribute_mappings`, and `omit_request_fields` remain supported and are merged with `controls`.

Provider introspection is generic: adapters translate provider API responses into provider-neutral catalog/account snapshots. Current adapters fetch OpenAI-compatible `/models` metadata, including OpenRouter-style `context_length`, `pricing`, and `supported_parameters` when present, OpenRouter-compatible `/auth/key` credit/account data, and Anthropic `/models` as a partial catalog. Discovered catalog models become routeable automatically if the provider reports their context window. For a model that is also in `[models]`, fields that the provider does not report come from the other sources, such as metadata overrides and the fallback catalog. A model that is only discovered has just what the provider reports: its capabilities are `chat` and, if the provider lists the parameters for them, `tools`, `json` and `reasoning`. No provider reports `code`, so brouter guesses that a model with `tools` has it. A missing price is unknown and counts as 0 in cost estimates. Configure the model to add what is missing.

Discovered models and those of the fallback catalog only fill gaps: they come after all configured models that can serve a request, whatever their score, price or the objective. The judge does not choose them over a configured model either. Among them, a model that is only guessed to have `code` comes last for a prompt that needs it.

```toml
[providers.openrouter.introspection]
enabled = true
catalog = true
account = false
```

Snapshots can be inspected with `GET /v1/brouter/introspection` and refreshed without restarting with `POST /v1/brouter/introspection/refresh`.

Configured resource pools can provide totals/refill timestamps when a live API only exposes usage, or can define entirely user-managed budgets:

```toml
[[providers.openai.resource_pools]]
id = "monthly-api-budget"
scope = "provider"
kind = "monetary_credit"
unit = "usd"
total = 100.0
refill_at_ms = 1764547200000
```

Supported pool kinds include `monetary_credit`, `subscription_allowance`, `token_budget`, `request_budget`, `rate_limit`, and `priority_allowance`. Supported units include `usd`, `tokens`, `requests`, `requests_per_minute`, `tokens_per_minute`, and `percent`.

Provider controls can declare both route variants and request-field translation:

```toml
[providers.openai.controls.virtual_variants]
service_tiers = ["standard", "priority"]
reasoning_efforts = ["low", "medium", "high"]

[providers.openai.controls.attribute_mappings.latency_class.priority.request_fields]
service_tier = "priority"

[providers.openai.controls.attribute_mappings.latency_class.standard]
omit_request_fields = ["service_tier"]

[providers.deepseek.controls]
omit_request_fields = ["reasoning_effort", "thinking"]
```

`openai-codex` expects brouter-owned sshenv keys such as
`BROUTER_OPENAI_CODEX_ACCESS_TOKEN`, `BROUTER_OPENAI_CODEX_REFRESH_TOKEN`,
`BROUTER_OPENAI_CODEX_EXPIRES_AT`, and `BROUTER_OPENAI_CODEX_ACCOUNT_ID`.
Create them with browser OAuth:

```sh
brouter auth openai-codex login --profile openai-max
```

For headless machines, opt into Codex device-code auth:

```sh
brouter auth openai-codex login --profile openai-max --headless
```

## `[models.<id>]`

- `provider` provider ID
- `model` upstream model name
- `context_window` optional integer, at least `1`; user-provided context metadata. A size that the provider reports takes precedence. If neither is known, brouter tries user metadata overrides and then the built-in fallback catalog.
- `input_cost_per_million` optional float; `0` means free. Each price is taken from the first source that has it: [metadata overrides](#modelsidmetadata_overrides) with `mode = "force"`, this setting, the live provider data, metadata overrides with `mode = "fallback"`, the fallback catalog. A price that no source has is shown as unknown and left out of cost estimates. Earlier versions preferred the live price and took `0` as unset; remove a `0` that was only a placeholder, or cost limits do not apply to the model. `brouter serve` and `brouter doctor` warn about a `0` that replaces a price.
- `output_cost_per_million` optional float; like `input_cost_per_million`, but resolved on its own
- `quality` optional integer 0-255
- `capabilities` array: `chat`, `code`, `json`, `tools`, `vision`, `local`, `reasoning`, `embeddings`. If set, this replaces what the provider reports.
- `attributes` optional map of arbitrary routing dimensions, for example `latency_class = "priority"`
- `display_badges` optional array of compact badges exposed in `x-brouter-display-badges`; when omitted, brouter derives badges for known attributes such as `latency_class`
- `max_estimated_cost` optional float; model-level per-request budget

Example provider-specific request mapping:

```toml
[providers.openai.controls.virtual_variants]
service_tiers = ["standard", "priority"]
reasoning_efforts = ["low", "medium", "high"]

[providers.openai.controls.attribute_mappings.latency_class.priority.request_fields]
service_tier = "priority"

[providers.openai.controls.attribute_mappings.latency_class.standard]
omit_request_fields = ["service_tier"]
```

A model with `attributes.latency_class = "priority"` will add `service_tier = "priority"` to OpenAI-compatible requests. The same routing attribute can also be used by `prefer_attributes` or `require_attributes` without making `service_tier` a brouter-specific concept.

## `[models.<id>.metadata_overrides]`

Use metadata overrides when the user intentionally knows more than provider APIs or brouter's fallback catalog. `mode`, default `fallback`, controls precedence:

- `force`: override all other metadata sources.
- `fallback`: use only when provider/cache/user model fields do not provide a value.
- `validate`: reserved for conflict reporting; currently does not override.

Fields:

- `reason` optional explanation, strongly recommended for `force`
- `source_url` optional source URL, strongly recommended for `force`
- `verified_at_ms` optional Unix timestamp in milliseconds
- `context_window` optional integer
- `max_output_tokens` optional integer
- `input_cost_per_million` optional float
- `output_cost_per_million` optional float
- `capabilities` optional array

Example:

```toml
[models.opus]
provider = "anthropic"
model = "claude-opus-5-6"

[models.opus.metadata_overrides]
mode = "force"
reason = "Provider API has not reflected the latest documented context window yet"
source_url = "https://platform.claude.com/docs/en/about-claude/models/overview"
verified_at_ms = 1798329600000
context_window = 1000000
max_output_tokens = 128000
capabilities = ["chat", "code", "json", "tools", "reasoning"]
```

## Built-in fallback catalog

When provider APIs do not expose context/pricing/capabilities and the user has not provided metadata, brouter can use an isolated curated fallback catalog in `packages/router/catalog/data`. This catalog is a last-resort source; route explanations include field provenance so users can see when fallback data was used.
