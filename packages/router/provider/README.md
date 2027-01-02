# brouter_provider

Provider registry primitives for brouter.

Build a `ProviderRegistry` from a loaded `BrouterConfig` with
`ProviderRegistry::from_config`, then pass it to a `ProviderClient`:

* `chat_completions` returns a buffered response.
* `chat_completions_response` returns a byte stream, for streaming requests.
* `chat_completions_best_effort` gives up `response_format` if the provider has no
  equivalent, for internal requests such as those to an LLM judge.
* `embeddings` works only with `open-ai-compatible` providers.
* `check` tells whether a provider answers and accepts its credentials, or that it does not say.
* `introspect` fetches live model catalog or account information, where the provider supports it.

## Provider kinds

* `open-ai-compatible` requires `base_url`, including any version prefix such as `/v1`.
  Set `wire_api` on the provider to `"responses"` (the default on `api.openai.com`) or
  `"chat-completions"` (the default elsewhere). This affects only chat requests.
  Responses providers must support streaming at `/responses`. For a buffered client request
  the router collects the events into one chat completion.
* `anthropic` defaults `base_url` to `https://api.anthropic.com/v1`.
* `openai-codex` uses ChatGPT/Codex OAuth credentials from an sshenv profile. It requires
  `auth_profile`, and `auth_backend` must be `sshenv` or unset. Create the credentials with
  `brouter auth openai-codex login --profile <name>`.

## Translation

Chat Completions requests and answers pass through. The Responses API, `anthropic` and
`openai-codex` routes translate text, images, system and developer messages, function tools,
tool choice, tool calls and results, JSON schemas, finish reasons, refusals and usage.

What a provider has no equivalent for gives `ProviderError::UnsupportedRequest`, with these
exceptions:

* The ChatGPT/Codex backend accepts no output limit, so `max_tokens` and
  `max_completion_tokens` are left out there. The log has one warning per model about it.
* `anthropic` requests have no `temperature` while `reasoning_effort` enables thinking.
* Hints such as `seed` and `user`, and fields this crate does not know, are left out silently.

| Request                                                        | `anthropic` | `openai-codex` |
| -------------------------------------------------------------- | ----------- | -------------- |
| `max_tokens`, `max_completion_tokens`                          | yes         | left out       |
| `stop`                                                         | yes         | error          |
| `response_format` of type `json_object`                        | error       | yes            |
| `n` above 1, `logprobs`, penalties, `logit_bias`, audio, files | error       | error          |

The Responses API follows the Codex column except that both output limits map to `max_output_tokens`.

Without an output limit, `anthropic` requests get the one in the model's metadata, or else 4096
tokens plus the thinking budget. The `anthropic` route also takes that API's own `image` and
`document` content blocks, and `cache_control` on text, images and tools.

To drop an unsupported field instead of getting the error, name it in the provider's `omit_request_fields`.

A converted stream ends with a finish reason, a usage chunk and `[DONE]`. If the upstream fails
or breaks off, it ends with an `error` event and a stream error instead.

## Configuration

A config loaded with `brouter_config::load_config` has presets applied, chosen by `preset` or else
the provider id: `openrouter`, `openai`, `anthropic`, `ollama` or `deepseek`. A preset fills
in an unset `kind`, `base_url` and, except for `ollama`, `api_key_env`. The provider id chooses no
preset if `kind` is set and the preset has another kind. `openai-codex` providers get no preset.

## Credentials

For `open-ai-compatible` and `anthropic` providers, `api_key_env` names the API key. If it is
unset, no key is sent. Otherwise the environment variable of that name is used first. If it is not
set or empty and `auth_backend` is `sshenv` or unset, the key is read from the `auth_profile` sshenv
profile, as `BROUTER_<name>` or `<name>`. If it is empty and there is no `auth_profile`, no key is
sent.

The sshenv vault is `auth_vault_path` if configured, otherwise `BROUTER_AUTH_VAULT`, otherwise
`~/.local/state/brouter/auth/vault`.
