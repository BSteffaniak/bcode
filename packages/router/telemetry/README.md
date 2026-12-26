# brouter_telemetry

Telemetry storage primitives for brouter.

## Usage

`TelemetryStore` records and reads the event types defined in
[`brouter_telemetry_models`](models/README.md):

- `TelemetryStore::memory()` (also the `Default`) keeps events in memory only.
- `TelemetryStore::sqlite(path).await` persists them to a SQLite database, creating it and its
  telemetry tables if needed. The path is used as given (`~` is not expanded).

```rust
let store = TelemetryStore::sqlite(Path::new("brouter.db")).await?;
store.record(&usage_event).await?;
store.record_routing_event(&routing_event).await?;
let sessions = store.sessions().await?;
```

`sessions()` summarizes routing events only, while `has_session()` also checks usage events. The
SQLite store rejects a routing event whose `event_id` is already recorded; the memory store does not.
