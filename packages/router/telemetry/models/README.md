# brouter_telemetry_models

Telemetry data models for brouter.

- `UsageEvent` describes one provider attempt, which can also be the question to a judge about the
  route; a request that is judged or falls back to other models can produce several.
- `RoutingEvent` is a structured event from request handling, categorized by `RoutingEventKind`.
- `SessionSummary` summarizes the routing events of one session; it does not count usage events.

To record and read them, use [`brouter_telemetry`](../README.md).
