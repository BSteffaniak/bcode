# brouter_cli

Command-line interface for brouter.

The binary is named `brouter`. Run it from the workspace with
`cargo run -p brouter_cli -- <command>`. See the
[brouter README](../README.md) for the service itself and the
[config schema](../docs/config.md) for `brouter.toml`.

## Commands

- `serve [--config <path>] [-p|--port <port>]`: start the HTTP router.
- `check-config [--config <path>] [--strict] [--json]`, also `validate`: report the
  errors and warnings that `serve` reports at the start. `--strict` fails on
  warnings too. An `api_key_env` that is not set in the environment causes a
  warning even when the key is in the auth vault.
- `doctor [--config <path>] [--json]`: validate the config and check that each
  provider's `/models` endpoint is reachable. `--json` skips the reachability
  checks. The checks read API keys from environment variables only, not from the
  auth vault, and `openai-codex` providers are not contacted. Currently, every
  `open-ai-compatible` provider is reported as `failed (missing base_url)`, even
  when `base_url` is set, so `doctor` without `--json` fails for such configs.
- `print-example-config`: print an example config.
- `route <prompt> [--config <path>] [--objective <name>] [--profile <name>]
  [--first-message=false] [--judge]`: print as JSON how a server just started with
  this config would route the prompt. Like the server, this fetches live provider
  data if the config says so, and can send the prompt to a configured judge when scores
  are close; `--judge` asks the judge regardless of its trigger.
- `sessions [--config <path>] list|show <session-id>|timeline <session-id> [--last <n>]|event <event-id>`:
  inspect recorded routing events. Each subcommand accepts `--json`.
- `auth <provider> login`: store credentials (see below).

## Config file

The first existing file of these is used: `--config`, `$BROUTER_CONFIG`,
`$XDG_CONFIG_HOME/brouter/brouter.toml` (or `~/.config/brouter/brouter.toml`
when `XDG_CONFIG_HOME` is unset), and `./brouter.toml`. A `--config` path that
does not exist therefore falls through to the next one. If none exists, `serve`
starts with providers detected from the environment; `check-config`, `doctor`,
`route`, and `sessions` fail. Providers detected from the environment, for
example through `OPENAI_API_KEY`, are also added to a config file that does not
define them, so requests can be routed to them.

## Credentials

`auth <provider> login` writes to an sshenv vault:

| Provider       | Default profile | Stored key         |
| -------------- | --------------- | ------------------ |
| `openai-codex` | `openai-max`    | OAuth tokens       |
| `openrouter`   | `openrouter`    | `OPENROUTER_API_KEY` |
| `opencode-zen` | `opencode-zen`  | `OPENCODE_API_KEY` |
| `openaicom`    | `openai`        | `OPENAI_API_KEY`   |

All accept `--profile`, `--vault`, and `--recipient-key <path-or-public-key>`.
The vault defaults to `$BROUTER_AUTH_VAULT`, or
`~/.local/state/brouter/auth/vault`. The recipient key is used only when
creating a vault and defaults to a discovered SSH public key.

`openai-codex` uses browser login, or device-code login with `--headless`. The
others accept `--api-key`, otherwise read the stored key's environment variable,
otherwise prompt for it. A key typed at the prompt is not shown.

For a provider to use a stored API key, set its `auth_profile`, set
`api_key_env` to the stored key name, and set `auth_vault_path` if you used
`--vault`. The environment variable takes precedence over the vault.

To use an `openai-codex` login, set the provider's `kind` to `openai-codex` and
its `auth_profile` (and `auth_vault_path` if you used `--vault`).

## Logs and state

Logs are appended to `router/brouter.log` in the Bcode state directory:
`$BCODE_STATE_DIR`, else `$XDG_STATE_HOME/bcode`, else
`~/.local/state/bcode`. The default telemetry database (`brouter.db`) and
introspection cache (`introspection.json`) are in the same `router` directory.

- `BROUTER_LOG_FILE`: another log path, or `off` to log to the terminal.
- `BROUTER_LOG_FORMAT=json`: JSON logs.
- `RUST_LOG`: log filter, default `info`.

`serve` stops on SIGINT and SIGTERM and writes its last log lines first.
