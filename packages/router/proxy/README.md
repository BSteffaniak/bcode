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
BROUTER_LOG_FILE=off cargo run --package brouter_proxy -- up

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

`brouter` needs a model provider: set a provider variable such as `OPENROUTER_API_KEY`,
or pass a config file with `--config`. See [Build and run](../README.md#build-and-run).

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
| `PROXY_HOST`    | `127.0.0.1`             | IP address to listen on   |
| `PROXY_PORT`    | `8581`                  | Port to listen on         |
| `PROXY_BACKEND` | `http://127.0.0.1:8582` | Backend URL to forward to |
| `PROXY_MAX_REQUEST_BODY_BYTES` | `67108864` | Request body limit; `0` disables it |
| `PROXY_BACKEND_TIMEOUT_MS` | `600000` | Longest time the backend may send nothing; `0` disables it |

## Logging

- `RUST_LOG=info` (default) - Request/response summary and backend output from `up`
- `RUST_LOG=debug` or `trace` - The proxy adds no logs of its own, but `up` passes the setting on to
  `brouter`, which at `trace` logs full chat request bodies, including prompts

`brouter` writes its logs to a file by default, `router/brouter.log` in the
[Bcode state directory](../README.md#build-and-run), so they do not appear in the
`up` terminal. Set `BROUTER_LOG_FILE=off` to see them there.

Request logs include:

- `request_id` - UUID for correlating requests (sent to the backend as `X-Request-ID`)
- `client_request_id` - `X-Request-ID` of the client, which the UUID replaces
- `method`, `path`, `backend_url`
- `content_type`, `content_length`
- `session_headers` - selected session ID headers

Response logs include `request_id`, `status`, `streaming`, and `context_headers`
(selected `x-brouter-*` headers).

## Configuration

Running `brouter-proxy` without a command is the same as `brouter-proxy serve`.
`up` ignores `PROXY_HOST`, `PROXY_PORT` and `PROXY_BACKEND`; use `--proxy-host`, `--proxy-port` and
`--backend-port`.

The proxy adds no authentication of its own: whoever reaches its port uses the accounts of the
backend. It therefore listens on `127.0.0.1`, where only this machine reaches it. To listen
elsewhere, for example in a container whose port is published, give an IP address: `serve --host
0.0.0.0`, `PROXY_HOST=0.0.0.0` or `up --proxy-host 0.0.0.0`. Do that only where a firewall or the
published port keeps others out; the proxy logs a warning.

Only `/v1/*` paths are forwarded, so set the backend URL without `/v1` and the client
base URL to `http://127.0.0.1:8581/v1`.

The backend gets its own name as `Host`, so hosted provider APIs work too.

## Errors

Errors of the proxy itself have an OpenAI-style JSON body with a message:

- `502` - the backend cannot be reached or breaks off before the response is complete
- `504` - the backend does not answer in time
- `413` - the request body is over the limit
- `400` - the request body cannot be read

A streamed response that already began cannot change its status. If the backend
breaks off, the proxy breaks off too, so the client sees an incomplete response.

## pi/opencode Integration

1. Start both services: `BROUTER_LOG_FILE=off cargo run --package brouter_proxy -- up`
2. Update provider configs to use port `8581`
3. Run pi/opencode and observe multiplexed backend/proxy logs
