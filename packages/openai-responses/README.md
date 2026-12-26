# bcode-openai-responses

OpenAI Responses API wire format types for Bcode.

This crate owns the serialized request/response shapes used by the OpenAI Responses API so that
multiple provider integrations can share one implementation of the wire format. Besides the data
types, it provides:

* projection of Bcode model messages into Responses input items, such as
  `model_messages_to_responses_input`
* helpers for decoding streamed responses, which report events through a `ResponsesEventSink`
  that the caller implements
* token-usage decoding for Responses and Chat Completions (`usage`, `ResponsesUsageDialect`)
* normalization of JSON schemas into the `OpenAI` strict dialect (`strict_schema`)

It deliberately contains no provider behavior. Authentication, endpoint construction, HTTP
transport, retry interpretation, conversation-reuse policy, and dialect-specific request shaping
remain owned by the individual provider integrations that consume these types.
