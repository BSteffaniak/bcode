# Plugin invocation safety

A plugin library is native code with the user's full access. This document is not about hostile
plugins; it says how the host keeps an ordinary plugin from reaching memory, work or authority of
a call that has ended.

## Who owns what

* BMUX's runtime (`bmux_plugin_runtime`, `bmux_plugin`) loads libraries, owns their ABI, and
  admits, cancels and retires calls. Bcode declares no ABI of its own.
* `packages/plugin` runs each call within one BMUX invocation scope and answers its host services.
* `packages/plugin-sdk` gives plugin authors safe types only. It has no callback types and no raw
  pointers.

A bundled plugin and a plugin library are served alike. The same contracts, admission, host
services, event credit and limits apply; the library's frames cross BMUX's ABI, and the bundled
plugin's do not.

## Host services

A call reaches its host through the port that BMUX binds to its invocation. The host checks for
every request that the port belongs to that live runtime, instance, activation and invocation
(`packages/plugin/src/shared_invocation_host.rs`). A port that a plugin kept is refused once the
call is over. A request never says whom it acts for.

Reading the settings answers at once, from memory. Everything else is asynchronous: an admitted
request holds the invocation open until it settles, and waiting for it blocks no thread that polls
the plugin. A completed answer is kept also when cancellation arrives with it.

What the host grants a call beyond its plugin's own settings is its `PluginInvocationAuthority`:
the credentials it may read, and the host that answers its services. Without one it gets neither.

## Events

A streaming call emits into a sink of the host. The consumer's window
(`packages/plugin/src/event_credit.rs`) says when the next event may come, so a slow consumer
suspends the plugin instead of queueing without a bound.

The sink can outlive the call, whose event handler is borrowed from the caller. So it holds only a
number, which `packages/plugin/src/invocation_callbacks.rs` resolves:

* An event is admitted while the call is open, and counted while it is delivered.
* Closing removes the number first and then waits for the events being delivered.
* A later event finds nothing and goes nowhere. Numbers are never used again.
* A panic of the handler does not reach the plugin, and concurrent use of the handler is refused.

Besides opening a library, this is the only unsafe code of `packages/plugin`. The registry is sharded,
so calls do not contend for one lock.

## Ending a call

1. The call settles, or is cancelled and then settles. Cancellation is a request, not an end.
2. New host requests and events are refused.
3. Admitted ones are waited for.
4. The invocation retires, and only then can its plugin be deactivated.

A panic of the plugin settles the call as failed and keeps the instance for cleanup. Work that a
plugin starts for a call must end with that call; the shell plugin joins its recording worker for
this reason.

## Tests

* `packages/plugin/src/invocation_callbacks.rs`: late events, closing while events are delivered,
  reuse of numbers, recursive use and panicking handlers.
* `packages/plugin/src/shared_invocation_host.rs`: requests of another or an ended invocation,
  cancellation, credential grants and limits.
* `packages/plugin/src/lib.rs`: the same events, host services and cancellation for the bundled and
  the library form of the hello plugin.
