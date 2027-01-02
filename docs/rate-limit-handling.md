# Rate-limit handling

Bcode separates provider-reported limits from application-owned admission control.

## Provider limits

Provider failures use `ProviderErrorCategory::RateLimit`. `ProviderError.retry` carries typed retry
information, including absolute reset time and provider-supplied delay when available. Provider auth
usage uses typed windows with limit, remaining usage, and reset timestamps; providers that support
banked reset credits expose them through the versioned auth operations. Missing provider fields
remain `None` rather than being estimated or fabricated.

Retry metadata is diagnostic and does not authorize an automatic retry. Retry/fallback policy owns
that decision and must still honor whole-turn cancellation and safety constraints.

### What happens at a limit

By default a turn of Bcode's own agent waits until the provider has usage again, for a few seconds
or for days. The terminal counts down meanwhile, and Esc ends the wait and the turn. The wait
survives a restart of the daemon.

* The time that the provider names is the **least** time to wait. Without one, or when the limit is
  still reached afterwards, the delays double from 2 seconds to 10 minutes.
* `[model.retry]` changes this:

```toml
[model.retry]
rate_limit_enabled = false          # end the turn with the error instead
max_rate_limit_retries = 5          # or give up after some tries
rate_limit_initial_delay_ms = 2000
rate_limit_max_delay_ms = 600000    # a later time that the provider names still counts
```

A rule of your own in `[[model.retry.rules]]` for the category `rate_limit` comes first, and
`enabled = false` turns off every retry. `bcode run` does not retry.

Sessions of native agents have a wait of their own: when the usage limit of a subscription ends a turn,
the session waits and [goes on after the reset](managed-external-sessions.md#usage-limits), or at once with
[another sign-in](managed-external-sessions.md#going-on-with-another-sign-in) if there is one.

## Application-owned limiters

`ApplicationRateLimiter` receives the complete transport-independent `AgentTurnRequest`, including
provider/model selection, metadata, messages, tools, parameters, and timeout. Implementations own:

* request keys and tenant/application identities;
* local or distributed storage;
* atomic counters and windows;
* synchronization, persistence, and availability policy;
* whether and when capacity is reserved or refunded.

`RateLimitMiddleware` invokes the limiter at the normal pre-provider middleware boundary for both
streaming and non-streaming requests. `Allow` continues normally. `Deny` returns typed
`BcodeError::RateLimited` with limiter ID, reason, and optional absolute retry time before network
work. Limiter/storage errors return typed `BcodeError::RateLimiter` and fail closed. Bcode does not
couple the lean core to a database, cache server, or distributed-lock implementation.

The limiter runs once for the complete logical SDK request, not once per provider retry or tool-loop
continuation. Applications needing per-provider-attempt accounting should implement that policy in
a provider round planner rather than accidentally double-charging middleware admission.
