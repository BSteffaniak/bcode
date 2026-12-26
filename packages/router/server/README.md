# brouter_server

HTTP server for brouter.

This is a library crate. Its entry point is `brouter_server::serve(config)`, an
async function that takes a `brouter_config_models::BrouterConfig`, must run on a
Tokio runtime, and listens on `server.host` and `server.port`. To run the server
from the command line, use `brouter serve` from the `brouter_cli` package.

When `server.api_key_env` is set, that environment variable must be set at
startup. Every endpoint except `GET /health` then requires its value as
`Authorization: Bearer <key>` or `x-api-key: <key>`.

See the [endpoint list](../README.md#current-endpoints) and the
[configuration schema](../docs/config.md).
