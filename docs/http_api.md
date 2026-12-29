# HTTP Server Endpoints

This document describes the HTTP API served by the Hugind server implementation in `src/server`.

## Base URL

The server listens on configured `host:port`. API routes are under `/v1`.

## Authentication & Access Control

If `server.api_key` or `server.api_keys` is configured, all protected endpoints require:

```http
Authorization: Bearer <api_key>
```

* **`inference` role**: `/v1/chat/completions`, `/v1/embeddings`, `/v1/models`
* **`admin` role**: all `inference` endpoints plus `/v1/monitor`, `/v1/state/*`, `/metrics`
* **Unauthenticated probes**: `/healthz` and `/readyz` always bypass authentication.
* **Per-key concurrency limits**: when `server.max_concurrent_per_key` or `api_keys[*].max_concurrent_requests` is exceeded, the server returns `429 Too Many Requests` (`rate_limit_exceeded`).
* **Tenant session isolation**: when authenticated, `X-Session-ID` and `X-Parent-ID` are automatically namespaced as `{key_id}::{session_id}` so keys cannot access or overwrite each other's KV cache sessions.

If no API key is configured, requests are unauthenticated.

## Endpoints

### `POST /v1/chat/completions`

OpenAI-style chat endpoint with optional SSE streaming.

Request body fields currently handled:

- `model` (string): echoed back in responses.
- `messages` (array, required, non-empty).
- `stream` (bool, optional): defaults to `false`.
- `stream_options` (object, optional): `{ "include_usage": true }` emits a final SSE chunk containing token `usage` before `[DONE]`.
- `tools` (array, optional): OpenAI-format function tool definitions (`{ "type": "function", "function": { "name", "description", "parameters" } }`). Parsed tool calls are returned in `message.tool_calls` (or streaming `delta.tool_calls`) with `finish_reason: "tool_calls"`.
- `tool_choice` (optional): `"none"` disables tool calling for the request.
- `max_tokens` (u32, optional): defaults to `1024`.
- `temperature` (f32, optional): defaults to `0.8`.
- `top_p` (f32, optional): defaults to `0.9`.
- `frequency_penalty` (f32, optional): mapped to repeat penalty as `1.0 + max(0, frequency_penalty)`.
- `response_format` (optional): `{ "type": "json_object" }` enables JSON grammar-constrained decoding.
- `enable_thinking` (bool, optional): defaults to `false`; enables model thinking/chat-template reasoning tags when `true`.
- `thinking_budget_tokens` (u32, optional): caps the number of generated tokens while inside `<think>...</think>` blocks; when the cap is reached, the server forces a closing `</think>` sequence.

Also accepted as an alias:

- `thinking` (bool, optional): same behavior as `enable_thinking`.
- `thinking_budget` (u32, optional): alias for `thinking_budget_tokens`.

Accepted but currently ignored:

- `presence_penalty`
- `stop`

`messages[].content` supports both:

- plain text string
- multimodal array with parts:
  - `{ "type": "text", "text": "..." }`
  - `{ "type": "image_url", "image_url": { "url": "..." } }`
  - `{ "type": "input_audio", "input_audio": { "data": "<base64>", "format": "wav" } }` (for models with an audio encoder in `mmproj`, e.g. Gemma 4)

Image URL constraints:

- Supports `data:*;base64,...` URLs.
- Supports `http://` and `https://` URLs (fetched server-side).
- Other schemes return `400`.

Optional headers for session control:

- `x-session-id`
- `x-request-id` (used only if `x-session-id` is absent)
- `x-parent-id`
- `x-fresh-session` (`true|false|1|0|yes|on`): hints the server to treat
  this request as a fresh conversation for system-prompt application logic.

Streaming behavior (`stream: true`):

- Response type: `text/event-stream`.
- Emits `data: <json chunk>` events (including `delta.tool_calls` when `tools` are invoked).
- Emits a final chunk containing `finish_reason` (and a usage chunk if `stream_options.include_usage` is `true`), then `data: [DONE]`.
- Engine failures are emitted as SSE `event: error`.

Non-stream response is a single `chat.completion` JSON payload including `usage: { prompt_tokens, completion_tokens, total_tokens }` and optional `message.tool_calls`.

### `GET /v1/models`

Returns one model entry:

- `id` = `config_name`, else runtime `model_name`, else `"unknown"`.

### `GET /v1/monitor`

Returns:

- `config_name`
- `server_state`
- `requests_processing`
- `requests_waiting`
- `tokens_per_sec_total`
- `tokens_per_sec_per_active`
- `slots_usage` (`active`, `total`)
- `memory` (`ram_usage_bytes`, `vram_usage_bytes`)
- `cache_stats` (`vram_sessions`, `ram_sessions`)

Note: `vram_usage_bytes` is currently always `null`.

### `POST /v1/embeddings`

Generates embeddings for one or many strings.

Request fields:

- `model` (string): echoed back in response.
- `input` (string or string array, required).
- `encoding_format` (optional, currently ignored).

Notes:

- Empty `input` array returns `400`.
- Response object is `"list"` with `data[]` entries containing float vectors.
- `usage.prompt_tokens` and `usage.total_tokens` are currently `0`.

### `POST /v1/state/save`

Queues KV-cache save for an active session.

Body:

- `session_id` (required): active session id.
- `template_id` (required): filename key for output.

Behavior:

- Writes to `<data_home>/sessions/<template_id>.bin` (`~/.hugind/sessions/...` on typical Unix setups).
- Returns `202` when queued.

### `POST /v1/state/idle`

Queues idle/evict action for an active session.

Body:

- `session_id` (required)

### `GET /v1/state/:id`

Checks whether a session state is currently available in any backing tier.

Availability is considered `true` when at least one of these is true:

- VRAM-backed state is bound to a live sequence for that session.
- RAM snapshot exists for that session.
- Disk state file exists at the session's tracked disk path.

Important current behavior:
- The server first looks up `:id` in in-memory session tracking.
- If the session id is not currently tracked, response is `404` even if an old
  disk file may exist.

Response (`200` when present):

```json
{
  "session_id": "<id>",
  "exists": true
}
```

Response (`404` when missing):

```json
{
  "session_id": "<id>",
  "exists": false
}
```

Client recovery pattern:

- Call this endpoint before continuing a prior chat session.
- If `404`/`exists: false`, resend full chat history on the next completion request.

### `DELETE /v1/state/:id`

Queues deletion for an active session id.

- `:id` is the session id.

## Response Codes (Common)

1. `200 OK` successful synchronous requests.
2. `202 Accepted` state mutation requests queued (`state/save`, `state/idle`, `state/:id` delete).
3. `400 Bad Request` invalid request data (for example empty `messages`, invalid image URL/data URL, empty embedding input).
4. `401 Unauthorized` missing/invalid bearer token when API key auth is enabled.
5. `404 Not Found` unknown session id on state endpoints.
6. `413 Payload Too Large` context reached when context-shift is unsupported by
   the backend/model.
7. `500 Internal Server Error` runtime/engine failures.
