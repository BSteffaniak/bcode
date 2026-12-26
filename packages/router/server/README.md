# brouter_server

HTTP server for brouter.

This is a library crate. Its entry point is `brouter_server::serve(config)`, an
async function that takes a `brouter_config_models::BrouterConfig`, must run on a
Tokio runtime, and listens on `server.host` and `server.port`. To run the server
from the command line, use `brouter serve` from the `brouter_cli` package.

`server.host` must be an IP address, such as `127.0.0.1` or `[::1]`, not a host
name such as `localhost`.

`serve` validates the configuration but does not fill in defaults. Load it with
`brouter_config::load_config`, or call `brouter_config::apply_default_config` on
a configuration built in code. Otherwise provider presets and environment
auto-detection are not applied, and without `telemetry.database_path` telemetry
is kept only in memory.

When `server.api_key_env` is set, that environment variable must be set at
startup. Every endpoint except `GET /health` then requires its value as
`Authorization: Bearer <key>` or `x-api-key: <key>`.

`serve` logs the configuration warnings. `brouter_server::explain` decides the route
of a request with the same code, without sending the request to the chosen model.
If an [LLM judge](../README.md#llm-judge) is configured, it may be sent the prompt,
which can cost money.

See the [endpoint list](../README.md#current-endpoints) and the
[configuration schema](../docs/config.md).
