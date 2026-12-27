# bcode-model-catalog

## Scoped support evidence

`EvidenceStore::new(state_root)` owns the optional
`model-support-evidence/evidence-v1.json` domain store, not the session database.
Provider integrations supply normalized observations after complete generation or
an explicitly classified definitive error. No prompt, response, raw error,
credential, endpoint URL or account identifier is represented in this contract.
Endpoint and account fingerprints must be domain-separated SHA-256 digests.
Admission order `(attempt_started_at_ms, attempt_ordinal)` governs reconciliation,
not response arrival. Assign ordinals before each actual attempt, including retries.
Success proves only its explicit exercised capabilities; a text-only request does
not establish tools, image, structured-output or cache support.

The document is bounded to 1 MiB/4096 retained capability observations. Evidence
lifetimes are limited to 30 days. Expired latest facts remain as tombstones, so an
older success cannot reappear after a newer denial expires. Version mismatches,
corruption and capacity failures preserve state and degrade only this optional
domain. Writers use a create-new lock and private temporary file, sync data, and
atomically rename on the same filesystem. A crashed writer lock or temporary file
requires explicit inspection/maintenance; normal reads never repair state.

`merge_provider_models_with_evidence` is the central discovered/catalog/evidence
union and emits `ModelCatalogHints.availability` decisions. Missing declarations
are unverified, not unsupported. Evidence is exact provider/auth/surface/endpoint/
account scoped; definitive provider-surface rejection can reconcile other accounts
on the same endpoint, while account denial cannot. Apply local ignore/visibility
policy after this union.

## Visibility of deprecated and unavailable models

Entries with the status `deprecated` or `unavailable` are not offered. A deprecated model that is
selected, configured, the provider's default or used by a session stays visible, and its display
name ends with `(deprecated)`. An unavailable model stays hidden. A successful model check does not
change this: it only shows that the serving target accepts the model.

This is about what is offered. A model that is selected is requested even when it is hidden; the
host never replaces it with another one.

## Offline trusted support publication

Shared publication is an explicit local operation, with no automatic upload or
external central service. The catalog maintainer authenticates/reviews evidence
origins and supplies a JSON `SupportTrustPolicy` containing `trusted_scopes` (an array of
`scope` objects as they appear in the evidence file; an observation from any other scope is
an error) and `removal_account_quorum` (at least two distinct accounts). Merely copying a local
evidence file does not establish trust. Allowlist only reviewed public serving
endpoints; private/custom endpoint behavior must never be promoted as another
public deployment's support. Account-denied observations never remove support.

```sh
bcode-model-catalog support-patch-prepare \
  --catalog catalog.json --evidence evidence-v1.json --policy trusted-scopes.json \
  --now-ms "$(date +%s)000" --output support-patch.json
bcode-model-catalog support-patch-apply \
  --catalog catalog.json --patch support-patch.json --policy trusted-scopes.json \
  --now-ms "$(date +%s)000" --revision reviewed-support-1 --output catalog-reviewed.json
```

Inputs and outputs are portable JSON documents (catalog input may come from
`build --format pretty-json`). Output is an atomic new artifact; existing files
are refused. Application revalidates trust and exact base revision, applies changes
to a clone, validates the resulting catalog, and only then publishes the result.
Additions create minimal missing entries without inferred capability/pricing data.
Removals record exact `unsupported_by` deployment targets; other deployments,
capabilities, global model status and operational metadata remain independent.
Later reviewed success restores only its target. The generated catalog artifact
is a catalog document, but the remote overlay does not apply support additions and removals in a
downloaded catalog: models already in a client's embedded baseline keep their local support
targets, and other models are added without any.


Loads hand-authored TOML model catalog definitions and builds static catalog artifacts for Bcode and
 the models site.

## Command line

Run from the repository root with `cargo run -p bcode_model_catalog -- <command>`.

* `validate [--source DIR]` checks the provider TOML in `DIR/providers/`. `DIR` defaults to
  `packages/model-catalog/catalog`.
* `build --output DIR [--source DIR] [--live DIR] [--format pretty-json|json]` writes
  `catalog.json`, `providers.json`, `providers/<id>.json` and `search-index.json`. `--live` merges
  live snapshot JSON files and also writes them under `live/`.
* `status` prints the bundled and remote catalog revisions. A revision is a hash of the names and
  contents of the provider files, so equal sources have equal revisions. Unless remote use is disabled, it may
  fetch and cache the remote catalog.
* `verify [--provider openai|bedrock]` sends a small completion request, which may be billed, to
  each candidate model (default provider `openai`). Narrow the run with `--id-pattern`,
  `--max-models`, `--catalog-only` or `--discovered-only`; `--dry-run` sends no completion requests
  but still needs credentials. The JSON report goes to stdout, after one line per model, or to
  `--output`. Models that fail do not change the exit status; check the report. See
  `verify --help` for the other options.

For `openai`, `--auth-mode auto` (the default) uses `BCODE_OPENAI_CODEX_ACCESS_TOKEN` or
`OPENAI_CODEX_ACCESS_TOKEN` if set, otherwise `BCODE_OPENAI_API_KEY` or `OPENAI_API_KEY`.
API-key requests go to `--base-url`, else `BCODE_OPENAI_BASE_URL` or `OPENAI_BASE_URL`;
subscription requests ignore these and use `BCODE_OPENAI_CODEX_ENDPOINT` or
`OPENAI_CODEX_ENDPOINT` if set.
`bedrock` requires `AWS_BEARER_TOKEN_BEDROCK` and takes its region from `BCODE_BEDROCK_REGION`
or `AWS_REGION` (default `us-east-1`). It reaches only OpenAI models on the Mantle endpoint, but
candidates include every Bedrock catalog model, so narrow the run with `--id-pattern '*openai.*'`.

## Offline xAI inventory

`catalog/providers/xai.toml` is embedded and published by the same generic artifact builder
as OpenAI and Bedrock. Grok 4.7 is the recommended coding model; 4.6, 4.5, 4.3, documented 4.20
variants remain available choices. xAI no longer lists Build 0.1; its status is unknown. Only exact documented aliases are included.
Prices include the inclusive 200k-prompt-token threshold and documented batch discounts. Sources
are the public xAI model Markdown pages, verified on December 27, 2026. Output caps are not inferred.

Legacy Grok 4, Grok 3 and Grok 4 Fast reasoning/non-reasoning concrete IDs are retained with
unknown current availability and pricing:
current model pages are unavailable, while legacy API documentation still names these IDs.
Grok 4's historical 256k context comes from its official launch announcement. Grok 3 limits and
support targets remain unknown. OpenAI's Grok family patterns continue to enrich explicitly
configured compatibility deployments; they are not xAI inventory or evidence of API availability.
The multi-agent research variant requires Responses, has no client-side/custom function tools,
and does not support `max_tokens`; it has no Bcode deployment and is marked unsupported for
ordinary coding. These limitations come from the dedicated multi-agent guide rather than the
model page's generic function-calling claim. No credentialed
requests or paid inference were used to verify catalog data; public documentation is not a live
account entitlement or end-to-end runtime acceptance test.

`load_cached_catalog(RemoteCatalogOptions::from_env())` is the synchronous offline startup loader.
It supplements the embedded baseline from the existing cache without fetching or writing.
Each cache file is limited to 16 MiB; expired, malformed, oversized and unknown-version overlays
are ignored. Partial remote fallback lists append to, rather than replace, the embedded baseline.
Recoverable error patterns merge by ID: a downloaded pattern replaces the embedded one with its ID
as a whole. It must therefore be complete: without `enabled_by_default = true` it is off, and without
a `scope` or a `match` it is ignored. In everything else, values that the download omits stay as
embedded.
The worker publishes xAI as curated data; only Bedrock currently has scheduled live discovery.

The default refresh reads `/v1/catalog.json` with HTTP validators. For a static mirror, set
`BCODE_MODEL_CATALOG_URL` to the full URL ending in `/v1/catalog.json`; custom API roots retain
`/api/v1/catalog`. `BCODE_DISABLE_REMOTE_MODEL_CATALOG=1` disables remote overlays. Refresh
never probes live endpoints for providers named in a download. Failed revalidation leaves the
current resolver snapshot intact and does not advance its successful-refresh timestamp.

The cache is in `BCODE_MODEL_CATALOG_CACHE_DIR`, defaulting to
`$XDG_CACHE_HOME/bcode/model-catalog/remote` or `~/.cache/bcode/model-catalog/remote`. Cached data
is fresh for 15 minutes and expires after 6 hours. `BCODE_MODEL_CATALOG_LIVE_DIR` names a directory
of local live snapshots applied by `ModelCatalog::load_bundled_with_remote_overlay` and
`load_bundled_with_remote_options` (and so by `verify`). `BCODE_MODEL_CATALOG_GENERATED_AT` sets the
`generated_at` value of loaded and built catalogs (default `1970-01-01T00:00:00Z`).

Browsing does not write the picker cache. Choosing a direct provider model saves that provider's
normalized listing in `model-inventory-v1.json` under the state directory. This disposable
24-hour preview contains direct plugin/model IDs and token limits only (16 providers, 128 models
per provider, 512 KiB total). Account, native and connection listings are excluded. Local rows
are searchable before discovery but never grant access or become executable on a failed check.

## Provider inventory audit

The registered provider plugins are OpenAI-compatible, Bedrock, JEV, auth broker and fake.
OpenAI-compatible registers OpenAI, OpenRouter, OpenCode Go and xAI startup routes. OpenAI and
Bedrock have embedded catalogs; xAI and OpenCode Go now do too. OpenRouter still lacks a provider-owned embedded catalog and catalog hint,
so its remote discovery cannot supply a dependable offline first-run choice. Other custom
OpenAI-compatible endpoints likewise have no authoritative provider-owned baseline. JEV owns a
narrow verified inventory; fake owns test inventory. No registered standalone Anthropic/Gemini
provider was found. Extending those inventories requires separate authoritative provider work,
not deriving concrete IDs, capabilities or prices from OpenAI wildcard enrichment.
