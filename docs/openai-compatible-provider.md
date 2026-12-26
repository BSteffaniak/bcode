# OpenAI-compatible provider

The bundled plugin `bcode.openai-compatible` serves OpenAI, xAI, OpenRouter, OpenCode Go and any other server with a Chat Completions or Responses endpoint. This page covers the settings of a compatible server and how its reasoning is handled.

## Configure a server

```toml
[model]
profile = "local"

[model.profiles.local]
provider_plugin_id = "bcode.openai-compatible"
model_id = "your-model-id"

[model.profiles.local.settings]
base_url = "http://localhost:8000/v1"
dialect = "chat_completions"
```

| Setting | Values | Default |
| --- | --- | --- |
| `base_url` | Root of the API, without `/chat/completions` | OpenAI |
| `dialect` | `chat_completions`, `responses_api`, `chatgpt_codex` | `chat_completions`; ChatGPT sign-in and xAI models choose their own |
| `reasoning_replay` | `off`, `reasoning_content`, `reasoning` | From the model catalog, otherwise nothing is sent back |

Each setting also has a form with the prefix `openai.`, which wins over the plain one. `BCODE_OPENAI_REASONING_REPLAY` or `OPENAI_REASONING_REPLAY` sets `reasoning_replay` where no setting does.

## Reasoning over Chat Completions

Bcode shows the reasoning that a server streams as `reasoning_content`, `reasoning` or the readable part of `reasoning_details`, live and like that of other providers. It counts as progress, so a model that only thinks is not ended as stuck. There is nothing to configure. When a server fills several of these fields, the text appears once. See [Reasoning presentation](reasoning-presentation.md) for hiding it.

### Sending reasoning back

Some models need their earlier reasoning back, above all between tool calls. Others refuse requests that hold it. Bcode therefore sends none back unless the catalog entry of the model or `reasoning_replay` names the field:

| Server | Setting |
| --- | --- |
| DeepSeek, Kimi (Moonshot), Z.ai | `reasoning_replay = "reasoning_content"` |
| OpenRouter | `reasoning_replay = "reasoning"` for models with plain reasoning text |
| OpenCode Go | None for the GLM and Kimi models in the bundled catalog; `reasoning_replay = "reasoning_content"` for others whose listing names that field |
| Others | See the documentation of the server; leave it unset when unsure |

`off` overrides the catalog. Any other value is refused with the error `invalid_reasoning_replay`.

* Reasoning returns unchanged with the assistant message it came with, in all later requests of the conversation. It uses input tokens, and servers may bill them.
* With `reasoning_content`, an assistant message without recorded reasoning carries a single space in that field, because DeepSeek and Kimi refuse messages that lack it, and an empty field may count as missing.
* The reasoning is kept as private provider data of the session, bound to account, endpoint and model. It is never sent to another provider, endpoint or model. A change of effort, tools or instructions keeps it.
* Compacting the conversation discards it. Later responses are recorded anew.
* At most 128 responses and 512 KiB of reasoning are kept; the oldest go first.
* A downloaded model catalog cannot turn this on or change the field. Only the bundled catalog and your settings can.
* It needs provider reuse, which is on by default. With `[model.conversation_reuse] mode = "off"` nothing is recorded.
* Signed or encrypted entries of `reasoning_details` are not sent back.

### Reasoning inside the text

Models whose server puts `<think>` tags into the answer text are not handled; the tags appear as text. Turn on the reasoning parser of the server instead, for example `--reasoning-parser` in vLLM and SGLang.
