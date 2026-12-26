# brouter-proxy

Lightweight forwarding proxy for LLM API requests with structured observability.

## Features

- **Request Forwarding**: Forwards `/v1/*` requests to any backend
- **Trace IDs**: Every request gets a UUID for correlation
- **Structured Logging**: Request/response metadata (bodies are not logged)
- **Environment-Based Config**: No config files needed

## Quick Start

```bash
# Build/start brouter and start the proxy in one terminal.
cargo run --package brouter_proxy -- up

# Configure pi/opencode to point to port 8581.
# Run pi or opencode and see backend/proxy traces in the same terminal.
```

For an installed binary, run:

```bash
brouter-proxy up
```

`up` needs Cargo and must be run inside this repository, even when installed. Without
`--no-build`, it builds `brouter`, then runs the `brouter` binary next to
`brouter-proxy`, or the one on `PATH` if there is none there.

## CLI

| Command                 | Description                                      |
| ----------------------- | ------------------------------------------------ |
| `brouter-proxy serve`   | Starts only the forwarding proxy                 |
| `brouter-proxy up`      | Builds/starts brouter and the proxy together     |
| `brouter-proxy up --no-build` | Uses `cargo run` for the backend instead of a prebuilt binary |

Useful options:

```bash
brouter-proxy up --config ./packages/router/brouter.example.toml --backend-port 8582 --proxy-port 8581
brouter-proxy serve --backend http://127.0.0.1:8582 --port 8581
```

| Variable        | Default                 | Description               |
| --------------- | ----------------------- | ------------------------- |
| `PROXY_PORT`    | `8581`                  | Port to listen on         |
| `PROXY_BACKEND` | `http://127.0.0.1:8582` | Backend URL to forward to |
| `PROXY_MAX_REQUEST_BODY_BYTES` | `67108864` | Request body limit; `0` disables it |

## Logging

- `RUST_LOG=info` (default) - Request/response summary and backend output from `up`
- `RUST_LOG=debug` or `trace` - The proxy adds no logs of its own; headers and bodies are not dumped

Request logs include:

- `request_id` - UUID for correlating requests (sent to the backend as `X-Request-ID`)
- `method`, `path`, `backend_url`
- `content_type`, `content_length`
- `session_headers` - selected session ID headers

Response logs include `request_id`, `status`, `streaming`, and `context_headers`
(selected `x-brouter-*` headers).

## Configuration

Running `brouter-proxy` without a command is the same as `brouter-proxy serve`.
`up` ignores `PROXY_PORT` and `PROXY_BACKEND`; use `--proxy-port` and `--backend-port`.

The proxy listens on all interfaces (`0.0.0.0`) and adds no authentication of its own.
Only `/v1/*` paths are forwarded, so set the backend URL without `/v1` and the client
base URL to `http://127.0.0.1:8581/v1`.

## pi/opencode Integration

1. Start both services: `RUST_LOG=trace cargo run --package brouter_proxy -- up`
2. Update provider configs to use port `8581`
3. Run pi/opencode and observe multiplexed backend/proxy logs
