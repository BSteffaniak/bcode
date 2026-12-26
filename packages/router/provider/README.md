# brouter_provider

Provider registry primitives for brouter.

Build a `ProviderRegistry` from a loaded `BrouterConfig` with
`ProviderRegistry::from_config`, then pass it to a `ProviderClient`:

* `chat_completions` returns a buffered response.
* `chat_completions_response` returns a byte stream, for streaming requests.
* `embeddings` works only with `openai-compatible` providers.
* `introspect` fetches live model catalog or account information, where the provider supports it.

## Provider kinds

* `openai-compatible` requires `base_url`, including any version prefix such as `/v1`.
* `anthropic` defaults `base_url` to `https://api.anthropic.com/v1`. Tool definitions and
  `tool`-role messages are not forwarded.
* `openai-codex` uses ChatGPT/Codex OAuth credentials from an sshenv profile. It requires
  `auth_profile`, and `auth_backend` must be `sshenv` or unset. Create the credentials with
  `brouter auth openai-codex login --profile <name>`.

## Credentials

For `openai-compatible` and `anthropic` providers, `api_key_env` names the API key. If it is
unset, no key is sent. Otherwise the environment variable of that name is used first. If it is not
set and `auth_backend` is `sshenv` or unset, the key is read from the `auth_profile` sshenv
profile, as `BROUTER_<name>` or `<name>`.

The sshenv vault is `auth_vault_path` if configured, otherwise `BROUTER_AUTH_VAULT`, otherwise
`~/.local/state/brouter/auth/vault`.
