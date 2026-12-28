# Dynamic Plugin Authentication Architecture

Bcode discovers authentication providers from enabled plugins. Generic host code owns secure enrollment and lifecycle plumbing; plugins own provider identity, credential requirements, interactive protocol behavior, and provider-specific interpretation.

## Ownership and dependency direction

### `bcode_provider_auth_models`

Owns portable, versioned registration and interactive-flow contracts:

* `AuthProviderContribution` and provider-local method IDs
* host-prompted `SecretFields` declarations
* renderer-neutral interactive requests, statuses, effects, diagnostics, and credential outputs
* validation bounds and schema versions

This leaf crate contains no vault, plugin-host, network, provider, CLI, or UI implementation.

### `bcode_plugin_sdk` and `bcode_plugin`

A plugin contributes its providers through the extension point `bcode.activation.activation-contributions/v1` (`bcode_plugin_sdk::activation`). The plugin host attaches the registering plugin ID as canonical ownership and builds a deterministic `AuthProviderRegistry`. Duplicate provider IDs, malformed contributions, and unsupported contracts fail closed.

Only enabled, successfully activated plugins contribute providers. Disabling a bundled plugin removes its auth contribution without changing unrelated providers or core Bcode operation.

### Provider and integration plugins

Plugins own:

* provider IDs and display names
* method IDs and credential declarations
* storage-key declarations for host custody
* API endpoints, OAuth/device-code behavior, token exchange, refresh, verification, and revocation
* provider-specific diagnostics and interpretation

A plugin registers `SecretFields` when the host can prompt for bounded hidden values. It registers `Interactive` when enrollment needs provider-owned browser, device-code, polling, or token-exchange behavior.

### Host authentication services

`bcode_provider_auth` and host orchestration own:

* provider/plugin/profile ownership checks
* declarative and runtime profile resolution
* hidden prompting for secret fields
* vault initialization, reads, writes, targeted deletion, and device-seal enforcement
* normalized effect rendering and bounded flow continuation
* runtime non-secret metadata and provider bindings
* invocation-scoped credential materialization

Generic host code routes by registered provider and method identity. It must not select behavior by matching `openai`, `xai`, `exa`, or another provider ID.

## Registration and method contracts

A plugin contributes its auth providers when it activates: it extends `activation::point::Point` and returns them from `activation::contributions`. A contribution has a schema version, provider ID, display name, and one or more methods. Its `purpose` says what the sign-in is for: `bcode`, the default, for Bcode's own requests, or `auth_broker` for a credential that only the auth broker lends to other programs. The setup and the connect screen offer only the former; `bcode auth login` and `bcode auth providers` know both.

`SecretFields` declares canonical credential IDs, backend storage keys, hidden prompts, optionality, and bounded local validation. The host validates and stores submitted values; plugins never receive vault custody merely to enroll a key.

`Interactive` declares the complete set of credentials a successful flow may return. Its plugin serves `auth/v1`, declared in `packages/provider-auth/models/bpdl/auth.bpdl` and generated into `bcode_provider_auth_models::auth_contract`, and declares that contract in its manifest and registrations; the host calls its `flow` operation with checked frames, renders normalized effects, and stores only declared terminal credentials. Flow credentials are `@secret`, so the generated response never prints them. Undeclared credentials fail before mutation.

Interactive effects are renderer-neutral:

* open an HTTP(S) browser URL
* display a verification URL and device code
* request a non-secret choice or confirmation
* wait for a bounded interval
* display non-secret informational text

Provider-native callback payloads, token responses, and HTTP errors remain inside the plugin.

A fresh bundled provider may be registered but not enrolled. That is a normal, non-mutating status:

```text
Provider: Exa
Plugin: bcode.web-search
Profile: exa
Configured: false
Available: false
Diagnostic [auth_profile_missing]: Authentication has not been configured for provider 'exa'.
  remediation: Run `bcode auth login exa`.
```

Status distinguishes this from invalid state. Explicit missing profiles, dangling bindings,
unverifiable ownership, and ownership mismatch still fail closed. Status never creates runtime
metadata or a vault. Login uses the registered method as the enrollment blueprint and persists only
owned, non-secret runtime profile and binding metadata.

## External static credential discovery

Secret-field declarations may include additive `discovery_sources` hints. Older hosts
may ignore these hints; they confer no access or import authority. Enabled providers
own exact environment names and known JSON paths/discriminators. The auth domain
bounds reads and, on Unix, walks relative paths with held directory descriptors and
`O_NOFOLLOW`. Other platforms currently reject file discovery rather than using a
racy confinement fallback. Environment sources remain available.

`bcode auth discover` prints only source metadata. `bcode auth import PROVIDER --source INDEX`
requires interactive review of the selected source, vault, and owned profile before
reading the selected value or unlocking storage. Existing credentials are never
replaced by import. OAuth tokens are not portable static keys and are not copied.

`bcode auth import --selected` copies the key the remembered model selection reads from a
launch environment variable (one the provider declares for the credential) into an owned
sshenv profile, with the same review, then points the remembered selection at that profile
instead of the variable. Work that outlives the launching shell, such as a workflow run, can
then resolve the credential from the vault.

`bcode auth import PROVIDER --profile NAME --stdin` saves the key on standard input, without questions,
for a script or a machine. It refuses a terminal, and a key that is saved already stays. `--undo` removes the
key again, but only if it is still the one on standard input. A plugin whose providers take one key
offers those to [machines](agent-sign-ins.md) with `bcode_provider_auth::machine_sign_ins`.

Automatic discovery respects `--no-credential-discovery`,
`BCODE_NO_CREDENTIAL_DISCOVERY=1`, and `[onboarding] credential_discovery = false`.
Any opt-out wins; explicitly selecting one source for import is independent of automatic
scanning. A source being available does not establish remote authentication success.

The sshenv dependency provides insert-if-absent and stale-snapshot
save rejection. New-library saves serialize their compare/write section using a stable
sidecar lock and encrypted-content digest. Older sshenv binaries do not participate;
stop older vault writers before using the new import operation. No vault-format change
is involved. Bcode follows sshenv's `master` branch with the resolved revision in `Cargo.lock`.

## Profile resolution and precedence

Resolution is deterministic:

1. an explicit CLI profile, with exact typed provider/plugin ownership
2. an explicit active auth-profile environment selection, only when exact ownership matches
3. an owned auth profile selected by the active model/wrapper profile, only when exact ownership matches
4. a declarative provider binding
5. a same-named declarative profile
6. a runtime provider binding and runtime profile
7. the provider ID as the profile name for new enrollment

Declarative profiles and bindings take precedence over runtime metadata. Explicit profiles selected
for a provider lifecycle command fail closed when provider/plugin ownership is missing or mismatched.
Ambient environment/model selections are hints only: unrelated, legacy-unowned, or mismatched
profiles are ignored so an explicit provider command cannot be hijacked by the active model wrapper.

Runtime metadata contains provider ID, owner plugin ID, backend, scheme, storage profile, vault path, credential-to-storage mapping, and device-seal selection. It never contains credential values. Pool enrollment registers a profile without replacing the provider's primary binding.

Provider-specific base URLs, model IDs, and request behavior are provider/model configuration, not generic authentication enrollment.

## Vault custody and secret delivery

Credential values are accepted only through hidden host prompts or successful terminal interactive responses. The host writes them directly to the selected `sshenv` vault profile through the ownership-checked lifecycle API.

Plaintext values must not be copied into TOML, runtime JSON, diagnostics, flow state, command arguments, snapshots, or logs. Runtime metadata stores storage keys and profile locations only. Device sealing is host-owned policy and is enforced during mutation.

At invocation time, the host resolves the selected profile and supplies only the credentials declared by the owning method. Normalized application/provider contexts receive canonical credential IDs; unrelated plugins and providers do not receive those values. Plugin code asks for them when it needs them, with `product_invocation(cx)?.host.configured_credentials([(provider_id, credential_id)])`, and never constructs host storage keys. The plugin's settings carry no secret.

A plugin whose manifest declares `credential_delivery = "invocation"` (the default is
`"configuration"`) never receives the configuration secret map. It reads credentials only through
the credential service of the invocation, and only for an invocation the host admitted and attached
a resolver to. The host refuses that service to every plugin without the declaration.

Refresh persistence and security inspection use the host service `provider-auth/v1`, declared in `packages/provider-auth/models/bpdl/provider-auth.bpdl` and generated into `bcode_provider_auth_models::host_contract` (`update-credentials`, `inspect-security`, `begin-refresh`, `dispatch-refresh`, `abandon-refresh`, `commit-refresh`). A plugin calls it through its invocation's host with the generated request types; credential values are `@secret`, so the generated types never print them. Plugins submit semantic provider/profile IDs and credential replacements; caller ownership, vault location, storage keys, device-seal policy, and mutation are derived and validated by the host. A `None` replacement removes an optional credential atomically with the other updates.

A refresh that rotates its credential uses four steps, because a rotated credential that is lost leaves the saved one unusable:

1. `begin-refresh` compares the plugin's snapshot with the vault and fences the auth profile. Other profiles in the vault are not affected. Set `staged` to announce step 2; without it the host treats the credential as sent at once.
2. `dispatch-refresh` records that the credential is about to leave the process. Call it when the connection is established and send the credential only after it succeeds. An admission that was never dispatched expires after a few seconds. The next change of the credentials then ends it, so a late dispatch is refused.
3. `commit-refresh` saves the complete rotation and ends the fence. Use the new credentials only after it succeeds.
4. `abandon-refresh` replaces step 3 when the credential may be used again: nothing was sent, or the provider clearly refused, as with status 429. The next request can then refresh again. A provider may also abandon after a completed server error and try again later, if a used-up credential is then refused and leads to a new sign-in.

A cancelled turn does not lose a rotation. From a successful step 2 until step 3 or 4, for at most 45 seconds, the host holds the cancellation back from the plugin and serves nothing but these two steps of that attempt. Let a dispatched exchange run to its own time limit. A host that embeds plugins opts in with `PluginInvocationAuthority::with_refresh_settlement`.

After any other failure, such as a lost answer or a crash after step 2, leave the fence in place. It blocks the credentials of that profile until the user signs in to it again. A complete sign-in, which gives at least every required field, replaces these credentials and ends the fence, and the old attempt can no longer commit.

Native plugins are trusted in-process code and are not sandboxed. These contracts prevent accidental custody and cross-plugin access through supported APIs; they do not provide adversarial isolation from arbitrary native code.

## Lifecycle and failure behavior

Canonical commands are:

```text
bcode auth providers
bcode auth login [<provider>] [--method <method>] [--profile <profile>]
bcode auth status <provider> [--profile <profile>]
bcode auth logout <provider> [--profile <profile>]
```

In an interactive terminal, omitted provider and ambiguous method choices are selected from enabled plugin registrations. Omitted accounts offer compatible existing profiles or a new profile; named contexts offer only declared accounts. Compatible subscription methods offer validated pool destinations and an authenticate-only choice that preserves existing membership, even when automatic pool enrollment is unavailable. Explicit flags bypass their corresponding choices. Cancellation, EOF, and invalid explicit selections never fall back to another identity. Without a terminal, omitted provider/method choices return actionable errors rather than reading input. Explicit legacy `--profile` enrollment without a registered provider retains API-key compatibility; bare login does not assume API-key authentication.

`--pool <pool>` selects an explicit runtime pool without changing the primary provider binding. Noninteractive enrollment without it joins or creates a marked automatic default pool for a compatible subscription; `--standalone` opts out of membership changes. Existing unmarked pools remain manual. The enabled authentication owner's optional `auth/v1` `pool-compatibility` operation declares the provider-local compatibility group and interactive methods; unsupported operations mean no automatic pooling, while malformed supported declarations fail closed. API-key methods do not qualify.

Shared enrollment planning validates ownership, context, compatibility, and destination before authentication. Completion occurs after secure storage, checks current configuration against the plan and compares runtime metadata under the registry lock, then publishes profile and membership together. Saved credentials and failed metadata publication are distinct outcomes. `automatic_provider` and `automatic_group` explicitly opt a declarative pool into managed enrollment; names and pool counts never imply that intent. Native managed-routing receipts are in-process, non-serializable provenance—not credential authority supplied by clients. Context-local enrollment remains declared-only; global runtime profiles are not inherited.

`--no-device-seal` records and applies the host-owned opt-out. Verification and revocation run only when the registered method advertises support.

Interactive flows are bounded and explicit. Pending responses must provide resumable state; terminal responses cannot reopen the flow. Malformed, oversized, unknown-version, failed, or cancelled responses terminate without storing credentials. Cancellation is sent back through the normalized flow operation when possible. Diagnostics are bounded and non-secret.

Missing plugins/providers, duplicate registrations, ownership mismatches, damaged vaults, missing profiles, and unavailable sealing backends produce actionable errors. Damaged vault state is not silently reset, repaired, or replaced during normal status, login, logout, or invocation.

## Provider-owned ambient credentials

`AuthSecretField.invocation_env` is an additive, version-compatible declaration of exact environment variable names permitted for request-local invocation. It is separate from `discovery_sources`: an import hint does not authorize ambient use. The selected enabled plugin's registered provider and secret-field method must match the requested provider; the host reads only those declared names. The judgement application path rejects missing/invalid values and conflicting names and never persists them or emits them in public diagnostics. A named judgement auth profile stays authoritative and never falls back to ambient keys; an empty auth profile explicitly selects the environment path without selecting a chat provider or turn model. Values must exist in the daemon's process environment, not merely in a client shell. Registration schema v1 contributions without this optional field have no ambient invocation authority. Existing chat and web-search invocation paths deliberately preserve their documented ordered first-populated-key and transient client-env behavior instead of adopting judgement's stricter agreement policy.

Bundled API-key integrations declare their conventional environment names in provider-owned auth registrations. The generic ordered lookup helper accepts a scoped reader, so chat invocation can honor client-supplied transient environment values before process environment, while web-search invocation retains daemon-process and explicit-reference precedence. Jev's explicit empty-profile path additionally requires matching keys to agree; that stricter policy is not retroactively applied to chat or web-search, where first-populated-key behavior is part of existing UX. OpenAI/OpenRouter/xAI declare their API-key methods; the OpenAI-compatible plugin uses the ordered declaration for its OpenAI and xAI conventional key fallbacks while continuing to resolve OAuth, saved credentials, configured custom environment names, and xAI-vs-OpenAI precedence itself. Web search registers Brave, Tavily, Exa, Perplexity, Gemini, Serper, and SerpAPI API-key methods and uses their declared ordered names for conventional fallback; configured secret references and host-owned, provider-scoped credentials retain precedence, and stored credentials participate in search/fetch auto selection and status. Existing non-Exa status metadata stays unchanged for explicit references or ambient-only credentials; integrated profiles report an `integrated_auth` source and plugin owner. Bedrock continues to use the AWS SDK credential chain rather than a generic API-key declaration. Provider registration does not change chat model identity or tool availability; newly enrolled web-search keys make their provider eligible for existing auto-selection. Neither model-native search nor no-key DuckDuckGo requires an API-key method.

## Guided account management

On an interactive terminal, `bcode auth` opens the account-management menu. Direct
`auth login`, `auth logout`, and `auth account remove` commands guide missing
provider/account selections using the same inline terminal choices. Explicit
arguments skip selection steps; destructive operations still present a review.
Back revisits earlier choices and Cancel before execution makes no changes.
Simple terminals use numbered prompts; noninteractive commands never prompt.

* **Sign out** deletes only the selected method's owned local credentials. Profile
  declarations, runtime enrollment, and pool membership remain for reauthentication.
* **Remove account** additionally forgets owned runtime enrollment and account state.
  Declarative profiles remain visible as configuration-defined slots: generated/Nix
  configuration is never rewritten. Remove declarations in their source configuration
  if those slots are no longer wanted.
* **Remote revocation** is an optional provider capability, not a synonym for local
  deletion. The review warns that remote effects can extend to other computers.
  Remote and local results are reported separately.

Account removal supports explicit multi-account selection. No account is selected
by default, including when only one exists. For noninteractive logout/removal,
select a provider and `--profile <name>` or `--all`, and pass `--yes` explicitly.
Each account's effects are reported independently; partial or uncertain outcomes
must be inspected rather than blindly replayed. Damaged credential stores are
never reset to make removal appear successful.

The account menu also exposes session-bound routing, labels, pauses and pool
preferences. Account-only routing never silently changes to another account after
sign-out/removal. Credential presence, remote authentication validity and routing
cooldown are separate facts; absence of cooldown is not proof of usable credentials.

## Compatibility

Legacy environment-backed profiles and conventional provider environment variables remain supported where the owning integration documents them. Deprecated top-level provider login commands may translate arguments into canonical registered methods during migration, but they are not extension points and must not retain independent credential/OAuth implementations.

OpenAI subscription pools are read compatibly from existing runtime state. New generic code does not invent OpenAI-specific defaults; plugin registration supplies method schemes and credential mappings.

Auth pools are ordered, provider-neutral collections and may contain any number of profiles. A
declarative `preferred_profile` moves one member to the front without reordering the others.
Interactive CLI/TUI promotion is persisted in non-secret user state, takes precedence over the
declarative default, and never rewrites configuration. Portable pool summaries and mutations cross
the client/server boundary; frontends do not read auth state files directly.

## Plugin author checklist

1. Depend on `bcode_provider_auth_models` and `bcode_plugin_sdk`; ordinary plugins must not add vault dependencies.
2. Register every provider and method during plugin activation.
3. Use stable, bounded IDs and declare every credential the host may store or deliver.
4. Read credentials through the invocation's host (`definition::product_invocation(cx)?.host`): `configured_credentials` with provider and credential IDs, or `credential` with the exact selection when the manifest declares `credential_delivery = "invocation"`.
5. Keep endpoints, token exchange, refresh, and provider-native errors inside the plugin, but persist refreshed credentials through the typed host operation.
6. Return only normalized effects and non-secret diagnostics.
7. Validate cancellation and terminal-state behavior.
8. Test malformed responses, missing credentials, ownership mismatch, redaction, and disabled-plugin behavior.
9. Keep API keys, tokens, codes, callback payloads, vault paths, and storage keys out of config, state, logs, fixtures, snapshots, and plugin-facing requests.

The Exa registration in `plugins/web-search-plugin` is one `SecretFields` example; the same plugin registers the other API-backed web-search providers. OpenAI browser and device methods in `plugins/openai-compatible-provider-plugin` demonstrate normalized interactive flows.
