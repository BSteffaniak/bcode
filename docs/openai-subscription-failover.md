# OpenAI subscription failover

Bcode can use multiple `ChatGPT`/Codex subscription logins for the same OpenAI-compatible provider. When one subscription reports quota or rate-limit exhaustion, Bcode records its cooldown. It can try the next configured subscription only before output begins and while the turn remains active.

## Canonical setup

Enroll the primary subscription through OpenAI's plugin-registered browser flow:

```sh
bcode auth login openai --method chatgpt
```

Use `--method device` for device-code enrollment. Add a named secondary subscription to the runtime failover pool:

```sh
bcode auth login openai --method chatgpt --profile openai-2 --pool openai
```

Pool enrollment does not replace the primary provider binding. API-key pools are not supported; provider-specific base URLs and models remain model/provider configuration rather than generic auth enrollment.

### Automatic subscription pools

For one pool policy shared by multiple model presets, see
[Shared authentication pool policy](shared-auth-pools.md). The explicit
`auth_pool_config` reference avoids copying this section into every preset.

With a provider that advertises compatible subscription methods, login without `--pool` joins or creates an explicitly managed default pool. OpenAI browser and device-code logins share the `subscription` group; API keys do not participate. For example:

```sh
bcode auth login openai --method chatgpt --profile openai-2
```

Use `--standalone` to register an account without adding pool membership. `--pool <name>` selects an explicit destination instead. Login reports whether membership was added and whether the destination is automatic or manual. A storage/publication failure is reported separately from successful authentication; do not assume repeating OAuth repairs metadata.

Existing unmarked pools stay manually managed, even when only one pool exists or its name is `openai`. To explicitly opt an existing pool into compatible automatic enrollment:

```toml
[auth.pools.openai]
provider_plugin_id = "bcode.openai-compatible"
automatic_provider = "openai"
automatic_group = "subscription"
profiles = ["openai"]
```

The provider and compatibility group are identities, not display names. Unknown, incompatible, ambiguous, or conflicting destinations fail closed rather than adopting a similarly named pool. Enrollment never rewrites declarative configuration. A fresh automatic OpenAI pool is named `openai-subscription-default`; name collisions are not adopted.

Native daemon-owned default routing can discover new managed members before the next turn, without restarting. Explicit account-only selection and unmarked manual pools retain their previous behavior. Caller-supplied runtime contexts, external resolvers, and retained credential custody remain snapshots: pool membership does not grant new credential-acquisition authority. A turn freezes its membership across retries and compaction. Existing member credentials are not refreshed by membership discovery; removed/readded profile names require a fresh native snapshot. A member whose credentials cannot be loaded (for example, signed out) is skipped in pool order and read again on the next request; the request fails only when no member has usable credentials, and the error names the members that were skipped. Named configuration contexts remain declared-only and never inherit global runtime accounts.


The deprecated `bcode login openai` and `bcode login openai --add-subscription` commands remain temporary compatibility shims. New automation and documentation should use `bcode auth login`.

Inspect the declared pool and any runtime cooldown state:

```sh
bcode auth pool status openai
```

Reset cooldown state if you know an account is usable again:

```sh
bcode auth pool reset-cooldown openai openai
# or reset all profiles in the pool
bcode auth pool reset-cooldown openai
```

The command fails if the change could not be saved, for example because another process holds the state. A damaged state file is kept next to the new one as `auth-pool-state.damaged-<time>-<n>.json`, and state starts empty.

If a token refresh fails before anything was sent, or the sign-in service refuses it (for example with status 429), the next request tries again. After a server error the refresh is tried again after a wait of 5 seconds, which doubles up to 5 minutes; if the service then refuses it, sign in again. If the outcome is unknown, for example after a lost connection, the account is blocked until you sign in to it again. Other accounts keep working.

List profiles:

```sh
bcode auth profile list
bcode auth profile show openai-2
bcode auth pool profiles openai
```

Refresh an existing secondary subscription token by passing its profile name:

```sh
bcode auth login openai --method chatgpt --profile openai-2 --pool openai
```

With a new profile name, canonical `--pool openai` enrollment registers another runtime profile, such as `openai-3`; passing an existing profile refreshes that profile in place.

Inspect banked reset credits:

```sh
bcode auth resets status openai
bcode auth resets status openai --profile openai-2
bcode auth resets status openai --profile openai-2 --verbose
```

Spend one banked reset credit explicitly:

```sh
bcode auth resets use openai --profile openai-2
# optionally target a specific provider credit id
bcode auth resets use openai --profile openai-2 --credit credit-123
```

`use` prompts for confirmation unless `--yes` is passed. To inspect what would be sent without calling the consume endpoint, use `--dry-run`.

## Declarative config

The CLI writes ordinary declarative config into your user `bcode.toml` (or `$BCODE_CONFIG`). It changes only its own keys and keeps comments, order and all other settings. If the selected account or pool belongs to another provider, the new account is selected instead and the command says so. A file that does not load is left alone with a message. A read-only file (for example managed by Nix) is left alone too; the choice is then [saved in state](getting-started.md#read-only-configuration). You can also author it directly:

```toml
[auth.profiles.openai]
backend = "sshenv"
provider_id = "openai"
owner_plugin_id = "bcode.openai-compatible"
scheme = "chatgpt"

[auth.profiles.openai.settings]
provider = "openai"
profile = "openai"
vault = "~/.local/share/bcode/auth.sshenv"
mode = "chatgpt"

[auth.profiles.openai-2]
backend = "sshenv"
provider_id = "openai"
owner_plugin_id = "bcode.openai-compatible"
scheme = "chatgpt"

[auth.profiles.openai-2.settings]
provider = "openai"
profile = "openai-2"
vault = "~/.local/share/bcode/auth.sshenv"
mode = "chatgpt"

[auth.pools.openai]
provider_plugin_id = "bcode.openai-compatible"
strategy = "failover"
profiles = ["openai", "openai-2"]

[model.profiles.openai]
provider_plugin_id = "bcode.openai-compatible"
model_id = "gpt-6.3-astra"
auth_pool = "openai"
```

Config declares the desired subscription candidates. Runtime quota/cooldown observations are stored under Bcode's state directory and do not mutate declarative config.

Pool selection is explicit: set `auth_pool` on the active model selection to opt into
multi-account routing. Selecting only `auth_profile` uses that account and does not infer
an `openai` pool from the authentication scheme. Pool and profile names are user-defined;
`openai` is an example, not a reserved pool name.

## Preferred profile and effective order

For account-first session switching, saved defaults, pause/resume, and labels,
see [Account selection and pause controls](account-selection.md). Pool preference
is an advanced ordering control, not an exclusive account selection.

Auth pools support any number of profiles. The first profile in effective order is the preferred
profile for failover and for `priming.include_primary` semantics. Declare a default without changing
the underlying profile list:

```toml
[auth.pools.openai]
provider_plugin_id = "bcode.openai-compatible"
strategy = "failover"
profiles = ["openai", "openai-2", "openai-3"]
preferred_profile = "openai-2"
```

Promote any member interactively from the CLI:

```sh
bcode auth pool promote openai openai-3
bcode auth pool clear-preference openai
```

The interactive choice is stored in user state and wins over `preferred_profile`; it never rewrites
declarative configuration. Promotion moves only the selected profile to the front and preserves the
relative order of every other profile. In the TUI, `/auth-pool` and `/subscriptions` open the same
generic profile picker. Pool status reports the effective order and preference source.

## Explicit reconciliation of split automatic pools

Pool names are identities, not aliases. Selecting `openai` does not inherit accounts from
`openai-subscription-default`. Conflicting automatic pools for the same provider/plugin/group
surface degraded status and block strict selection and managed-default routing.

```sh
bcode auth pool reconcile --source openai-subscription-default --destination openai
bcode auth pool reconcile --source openai-subscription-default --destination openai --apply
```

The default is a read-only preview. The destination must be a declared automatic pool with the
same verified owner and compatibility group. The source must be runtime-only and no loaded model
selection may reference it. Conflicting credential destinations, seal policy, preferences, or
observations reject the operation. Credentials and provider bindings are unchanged. References
from other configuration files or clients must be updated explicitly.

Apply with pool activity quiescent, especially while older daemon artifacts are running: old
artifacts do not participate in observation locking. Reconciliation locks and revision-checks the
registry, retains a registry backup, atomically copies observations while retaining their source,
then atomically publishes destination membership and removes the redundant runtime pool. New
observation writers share a filesystem lock. Failed publication leaves source observations intact
for retry. Unknown registry/observation fields are not discarded. Restart affected clients to resolve
new membership; do not reset credentials or copy tokens between machines. Membership remains
machine-local even when declarative Nix policy is shared. Priming policy is independent of whether
pool routing is enabled.

## Routing strategies

Auth pools default to failover routing. On quota exhaustion or a rate limit, an active request can move to the next profile in configured order only if it has produced no semantic output.

Use `strategy = "round_robin"` to rotate the host-selected profile for each request:

```toml
[auth.pools.openai]
provider_plugin_id = "bcode.openai-compatible"
strategy = "round_robin"
profiles = ["openai", "openai-2", "openai-3"]
```

Round-robin selection is recorded after successful requests, so the next request starts with the following profile. This intentionally starts provider reset timers across subscriptions earlier instead of draining one subscription before touching the next.

You can also enable priming as a gateway before the configured strategy. Priming selects unprimed profiles before normal failover or round-robin routing, then returns to the configured strategy after those profiles have succeeded once:

```toml
[auth.pools.openai]
provider_plugin_id = "bcode.openai-compatible"
strategy = "round_robin"
profiles = ["openai", "openai-2", "openai-3"]

[auth.pools.openai.priming]
enabled = true
include_primary = false
reprime_after = "7d"
```

`include_primary = false` primes only secondary subscriptions. `reprime_after` treats old priming successes as stale after the configured duration (`s`, `m`, `h`, or `d`).

## Cooldowns

When a provider refuses an account and names the time of its reset, the account rests until then.
Only when it names none do the cooldowns of the pool apply:

```toml
[auth.pools.openai.quota]
rate_limit_cooldown = "30m" # rate limits; default 5h
weekly_cooldown = "2d"      # weekly quotas; default 7d
unknown_cooldown = "1h"     # any other quota failure; default 5h
```

A value is a text: a whole number with the unit `s`, `m`, `h` or `d`, or one without a unit for
seconds, as in `"1800"`. A number without the quotes is an error in the file, as for other texts. Any
other text is ignored with a warning in the session, and so is what exceeds the maximum of 30 days.

All projects share the accounts and their cooldowns, so `quota` is ignored in the `bcode.toml` and
`.bcode/bcode.toml` of a repository. Set it in your own configuration. A change applies to failures from then on, not to cooldowns
that already run; `bcode auth pool reset-cooldown` ends those.

## Provider-native reuse safety

Bcode scopes provider-native conversation reuse state by auth profile. The host selects the subscription before planning reuse, so native provider response IDs and encrypted reasoning state are reused only with the same auth profile. If OpenAI quota handling falls back to a different subscription after the request was built, the plugin suppresses provider-native reuse state for that fallback request.

## Session-local authentication failover

An authentication rejection remembers the failed credential revision only within the current
session and pool. Subsequent requests exclude that revision before priming, model selection and
provider-native reuse/cache planning, avoiding a rejected primary request on every round. No
configured order or interactive preference is changed. A new session uses the configured order;
changed credentials become eligible again in the existing session. If every member is rejected,
Bcode returns a reconnect-required error instead of retrying the known failures indefinitely.

Health observations are disposable, bounded and machine-local, keyed with session-scoped digests;
credential values are not stored in routing state. They can survive a daemon restart but do not
promote a fallback account globally. Eviction can cause an old failed credential to be probed again.
Quota cooldowns and round-robin policy remain separate. Ordinary healthy profiles still follow the
configured strategy; session failure health does not permanently pin any account. The first fallback
still clears cross-account continuation state; subsequent host-planned requests use the healthy
profile directly, so its native continuation state can be retained safely.

## Failover behavior

Bcode records the cooldown on a quota error even when it cannot retry. Once the turn has been cancelled or any text, reasoning activity or tool call has started, Bcode stops without sending the request to another account. Otherwise it can try the next available profile. When all profiles are unavailable, the pool may wait for reset or report exhaustion.
