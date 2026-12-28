# Prompt Cache Architecture

Bcode treats provider prompt caching as a first-class domain: how a model's cache is expected to
behave is derived from normalized capability claims, the host plans cache breakpoints from those
same claims, and observed behavior is judged by one analyzer regardless of whether the observation
came from a live provider, a test double, or persisted session history.

## Ownership

| Concern | Owner |
| --- | --- |
| Declaring what a model's cache can do | `packages/model-catalog/catalog/providers/*.toml` → `bcode_model_catalog` → `ModelCacheInfo` |
| Expected behavior derived from claims | `bcode_prompt_cache::expectations` |
| Host-side breakpoint planning | `bcode_prompt_cache::planning` (called by `bcode_server`) |
| Judging observed rounds | `bcode_prompt_cache::analysis` (the only place cache-ratio math lives) |
| Driving a provider through cache workloads | `bcode_prompt_cache::scenarios` |
| Deterministic reference cache | `bcode_prompt_cache::simulation` (feature `simulation`) |
| Portable types shared by all of the above | `bcode_prompt_cache_models` |
| Wire formats (`cache_control`, `prompt_cache_key`, point budgets) | provider plugins |

Provider plugins never become inputs to expectation derivation: no code in `bcode_prompt_cache`
matches model identifiers. A model that behaves differently declares the difference in the
catalog.

## Capability claims

`CatalogCapabilities` carries four cache fields:

* `prompt_cache` — the provider discounts or controls cached prefixes at all.
* `explicit_prompt_cache` — the caller marks breakpoints (Anthropic-style). When false and
  `prompt_cache` is true the cache is automatic-prefix (OpenAI-style).
* `prompt_cache_ttl_seconds` — explicit TTLs the model accepts.
* `prompt_cache_min_prefix_tokens` — the shortest prefix the provider will cache. Required when
  `explicit_prompt_cache = true`, because breakpoints on shorter prefixes are never reusable.

`validate_catalog` rejects TTLs priced in `cache_write_input` rules that are not advertised, and
advertised TTLs that carry no TTL-specific price when any TTL is priced.

These normalize into `ModelCacheInfo { capabilities, ttl_seconds, min_prefix_tokens }`, which is
what the planner, the scenario suite, and the eval executor consume.

## Planning

`plan_prompt_cache` removes stale points, then for explicit-cache models places up to
`MAX_CONVERSATION_CACHE_POINTS` conversation points on completed user messages and tool results,
excluding the mutable tail so the newest point advances each round. Two rules keep points useful:

* a point is placed only when the estimated prefix through it (system prompt + tools + messages)
  reaches `min_prefix_tokens`, falling back to `DEFAULT_MIN_PREFIX_TOKENS` (1024) when the
  catalog does not say;
* the conversation budget is `DEFAULT_MAX_CACHE_POINTS` minus one for the system prompt and one
  for tool definitions when present, so a request never exceeds the provider's per-request limit
  and provider-side drops indicate a real bug rather than expected trimming.

Automatic-prefix models receive hints (`mode`, `key`, `cache_system_prompt`, `cache_tools`) but no
message points.

With the mode `off`, the plan is `PromptCacheHints::off()` and no points. Default hints are not off:
their mode is `auto`. Requests that the host sends beside a turn, such as summaries, carry the
configured `off` too, through `apply_auxiliary_prompt_cache`. Every provider plugin calls
`ModelTurnRequest::enforce_prompt_cache_mode` before it builds a request, so leftover points and
contradictory hints or provider options cannot ask for caching.

Newer OpenAI models cache on their own unless a request selects the `explicit` mode. With caching
off, the Bedrock Mantle Responses request therefore keeps `prompt_cache_options.mode = "explicit"`
without any breakpoint for models that declare `explicit_prompt_cache`: that mode without a
breakpoint neither reads nor writes the cache. The adapter knows them by the metadata
`model_cache_capabilities`, so the host also adds it to requests beside a turn when caching is off.

## Verification

`run_prompt_cache_scenarios` works over any `BlockingModelProviderInvoker` and reports a versioned
`PromptCacheVerificationReport`:

| Scenario | Checks |
| --- | --- |
| `cold_request` | fresh key reports no reads; points accounted; no drops |
| `warm_same_prefix` | identical repeat reads ≥ `min_warm_read_ratio` of input |
| `growing_conversation` | cached tokens never shrink across appended turns |
| `tool_loop` | hit ratio, monotonic reads, bounded late uncached tail, bounded write amplification |
| `ttl_matrix` | each advertised TTL accepted and echoed; unadvertised TTL fails closed |
| `mode_off` | no points, no writes with caching disabled |
| `budget_overflow` | over-budget points dropped with accounting, not an error |

Scenarios inapplicable to the advertised mechanism are reported as skipped, never passed.
Thresholds live in `PromptCacheThresholds` with conservative defaults and are overridable.

Three consumers run the suite:

* `packages/prompt-cache/tests/fake_provider_round_trip.rs` runs it against the fake provider's
  `fake-cache-explicit` and `fake-cache-prefix` models, which are backed by the reference
  simulator. This is the CI proof that planner, scenarios, analyzer, and simulator agree.
* `packages/model-provider-runtime/tests/fake_provider_conformance.rs` requires the public
  provider conformance suite's `prompt caching` case to pass for those models.
* `bcode model verify-cache` runs it against the configured live provider (credentials required)
  and prints a per-scenario table or, with `--json` / `--output`, a versioned report envelope
  containing every model's `PromptCacheVerificationReport`. It exits non-zero when any applicable
  scenario fails or a model's suite cannot run. Use `--id-pattern` to select models,
  `--tool-rounds` / `--conversation-turns` to lengthen workloads, and `--min-prefix-tokens` to
  supply a minimum for models whose catalog entry omits one.

  ```sh
  bcode model verify-cache --id-pattern 'global.anthropic.claude-fable-5-1' --tool-rounds 12
  ```

## Analysis

`analyze_rounds` and `analyze_warm_repeat` take `CacheRoundObservation`s built from normalized
`TokenUsage` (via `uncached_input_tokens()` / `has_valid_input_breakdown()`) and
`ProviderRequestProjection`. `CacheRoundObservation::from_session_usage` builds the same
observation from persisted session usage so eval telemetry and live verification judge identical
numbers. Measurements use stable string keys from `bcode_prompt_cache_models::measurement` so they
can flow into eval artifacts unchanged.

The cache planner is not a billing oracle. Session cost uses each attempt's provider-reported
ordinary input, cache reads, cache writes (including separately reported TTLs), and output with
request-time pricing. A provider/model/auth switch can be cold, warm, partially cached, or evicted;
no previous request's cache count is carried into the next request's cost. Missing counters are
unknown unless the provider contract or complete detailed usage proves a zero. Detailed input and
output must both reconcile with aggregates. Ambiguous cached-audio splits remain unpriced rather
than assigning all cached tokens to text. Actual response service tiers override request defaults.
OpenAI usage normalization preserves `input_tokens_details.cache_write_tokens` (and the compatible
`prompt_tokens_details` shape / `cache_creation_tokens` spelling). Cache writes are disjoint billed
subsets of input, alongside reads—not extra tokens added to input. Missing or null write counts stay
unknown rather than becoming zero. Models with separately priced writes therefore remain unpriced
when the provider omits that field; historical observations produced before the adapter preserved it
cannot recover the lost count from input/cache-read totals alone. Repricing requires those facts.

See [session persistence](session-persistence-architecture.md#usage-facts-and-replaceable-cost-projections) for
cumulative projection and interruption coverage.

## End-to-end eval

`fixtures/evals/prompt-cache/suite.toml` runs a real Bcode session through a twelve-file
`filesystem.read` loop twice: `cached` with `[model.prompt_cache] mode = "auto"` and `control`
with `mode = "off"`, via per-variant `config_toml` overlays on isolated daemons. The `cached`
variant also restarts its daemon and sends a same-session follow-up, which must still hit the
cache. Judges assert hit ratio, late-tail, write amplification, and post-restart reuse for
`cached`, zero reuse for `control`, and a run-level `[[comparisons]]` entry requires cached
uncached-input to be at most 35% of control.

The suite is model-agnostic across explicit-breakpoint caches: point the daemon configuration at
any such provider/model. Automatic-prefix providers cache regardless of host hints, so their
`control` variant reuses as much as `cached`; verify those with `bcode model verify-cache`, whose
`mode_off` scenario only asserts what the host controls. CI runs the suite against the fake
provider's `fake-cache-explicit` model (`scripts/check-prompt-cache-eval.sh`), which persists its
simulated cache beneath `BCODE_STATE_DIR` so a restarted daemon sees the same entries a real
provider would. Live runs use the same suite against a credentialed model:

```sh
bcode eval run fixtures/evals/prompt-cache/suite.toml
```

The same script runs `fixtures/evals/prompt-cache/tool-loading.toml`, which compares the modes of
[tool loading](tool-loading.md).

## Adding a cache-capable model

1. Declare `prompt_cache`, `explicit_prompt_cache`, `prompt_cache_ttl_seconds`, and
   `prompt_cache_min_prefix_tokens` in the provider catalog entry; add TTL-specific
   `cache_write_input` pricing rules.
2. `cargo test -p bcode_model_catalog` — validation catches inconsistent declarations.
3. Run the live scenario suite against the model and fix adapter behavior until every applicable
   scenario passes.

The repository skill `.bcode/skills/verify-prompt-cache` walks agents through running both harnesses,
interpreting every scenario and measurement, and tracing failures to the catalog, planner, adapter,
or provider.

## Live diagnostic baseline (2026-09-04)

Verification with the release binary, ChatGPT auth, and 12 tool rounds authenticated successfully
across the tested models. Spark, GPT-5.4-mini, and GPT-5.5 passed all applicable scenarios. Astra
passed on retry after a warm-repeat miss. Luna and Terra had tool-loop cache drops on both initial
runs; Sol passed on retry after an initial drop. TTL and point-budget scenarios were skipped for
these automatic-prefix models, not counted as passes.

A separate no-pool run using one credential profile still reproduced Luna's drop (12,800 cached
tokens to zero at the fifth request), ruling out pool switching as a necessary cause. Sol and Terra
passed that run. These observations do not yet isolate provider routing from request adaptation;
compare consecutive provider request projections before changing capability claims or expectations.
Do not weaken thresholds to hide these failures. Scenario round ordinals are zero-based.

GPT-5.4 was rejected as unsupported for the tested ChatGPT account. That account-scoped rejection
is not sufficient evidence to remove support globally. A direct subprocess check confirmed failed
verification exits with status 1; earlier shell-wrapped status observations were misleading.

## Codex turn routing

The OpenAI-compatible plugin captures `x-codex-turn-state` on successful Codex responses and
replays the first token for subsequent requests in the same application turn. This follows
OpenAI Codex's turn-scoped sticky-routing contract, not a Luna-specific cache heuristic.
The host supplies normalized `application_turn_id` metadata across tool rounds, separate from
per-request IDs. Callers without that metadata use the request turn ID as their scope.

Tokens remain ephemeral and provider-private: they are never persisted, logged, or placed in
frontend events. Routes are scoped by session, application turn, endpoint, model, auth profile,
and account, with a 256-entry bound, one-hour idle expiry, and a 16-KiB token limit. A new user turn
cannot inherit the prior turn's route. Eviction loses an optimization rather than changing
conversation history or retry behavior.

Initial single-profile Luna verification after adding this handling passed two of three runs;
the remaining run still dropped cached input to zero. Three further release-binary runs using the
normal `openai.toml` pool likewise passed twice and failed once (zero cached tokens at round 7).
Sticky routing is therefore a protocol correction, not proof that Luna's intermittent cache misses
are resolved. Live reports do not yet establish whether the provider supplied a routing header on
the failing requests; wire-level presence/replay diagnostics are the next required evidence.

Reference: OpenAI Codex `codex-rs/core/src/client.rs`, `ModelClientSession` documentation,
revision `be2684ede0c3aa3e7789c4d83ad6a98ff5fe5b87`: replay the first `x-codex-turn-state`
response token throughout one turn, never across turns.

## Codex reasoning replay

The Codex surface is stateless (`store = false`), so the OpenAI-compatible plugin replays the
provider's encrypted reasoning items itself. Automatic-prefix caching only reuses a request's
prefix while every earlier input item is byte-identical, so each reasoning item must keep the
position it was produced at. The plugin's opaque `provider_state` records, for every reasoning
item, the call id of the first function call its response emitted after it, and accumulates
those anchored items across responses. Each request replays every retained item immediately
before its anchor call; items whose call is no longer projected (compacted or omitted history)
are skipped. A response that ends without a function call leaves its items unanchored; they are
placed before the trailing tool exchange and superseded by the next response.

Retained items are bounded per conversation (`MAX_RETAINED_REASONING_ITEMS`,
`MAX_RETAINED_REASONING_BYTES`). Exceeding a bound evicts the oldest items down to half of each
bound at once, so the resulting prefix break happens rarely instead of on every later response.
The state remains provider-private: the host stores and returns it without interpreting it.

The host keeps one opaque state per session, provider plugin, model, account and context format.
A change of system prompt, tools or parameters such as the effort keeps it, because the messages it
belongs to stay as well. The response that `previous_response_id` continues is stored separately,
under a key that includes those three. Compaction discards both.

## Claude thinking replay on Bedrock

Claude expects the thinking of a response that called tools back together with the tool results,
signed and unchanged. The Bedrock plugin keeps it in its opaque `provider_state`, on Converse and
on the Anthropic Messages surface: for every response with tool calls the exact order of thinking,
redacted thinking, text and calls. The next request rebuilds that response as one assistant message.

A round is replayed completely or not at all. It is left out when its calls or text are no longer
in the transcript as recorded, or when the effective model or wire surface differs. Final answers
without a tool call are not kept, because the API does not need their thinking. Earlier tool rounds
keep their thinking in later turns, so that the request prefix does not change.

With a thinking budget the API refuses to continue a tool loop that lost its first thinking block.
Such a request goes out without thinking. Adaptive thinking has no such rule.

If Bedrock refuses a request with replayed thinking as invalid, the plugin discards all recorded
thinking of the conversation, since the refusal does not say which round it means. When nothing was
streamed yet, it sends the request once more without that thinking, under the rule above. A refusal
inside the stream ends the attempt. A refused replay is never sent again.

Retained rounds are bounded per conversation (`MAX_RETAINED_ROUNDS`, `MAX_RETAINED_BYTES`) and
evicted in bulk as above, except the round that began the open tool loop. Setting
`model.conversation_reuse.mode = "off"` keeps the host from storing any of this.

## Related documents

* `docs/model-provider-contract.md` — conformance and capability truthfulness
* `docs/eval-architecture.md` — eval boundary rules the cache eval suite follows
