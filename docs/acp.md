# Hugind ACP Bridge (`hugind acp`)

`hugind acp` runs an **Agent Client Protocol (ACP)** JSON-RPC 2.0 server over
stdin/stdout so desktop clients (such as Desk420, Zed, or JetBrains) can use a
local or centralized Hugind inference server as an agentic coding assistant.

## Architecture

```
Desktop Client (e.g. Desk420)
        │  stdio (newline-delimited JSON-RPC 2.0 / ACP)
        ▼
  hugind acp  (runs locally on user's laptop: tools, files, shell, sessions)
        │  HTTPS + Authorization: Bearer <key> + X-Session-ID
        ▼
  Centralized Hugind Server  (GPU box: llama.cpp, OpenAI tools, KV cache, RBAC)
```

## Usage

```bash
hugind acp \
  --url https://ai.company.internal/v1 \
  --api-key "$HUGIND_API_KEY" \
  --model qwen3-32b
```

### Flags & Environment Variables

| Flag | Env Var | Default | Description |
|---|---|---|---|
| `--url` | `HUGIND_URL` | `http://127.0.0.1:8080/v1` | Base URL of the local or centralized Hugind server |
| `--api-key` | `HUGIND_API_KEY` | *(none)* | Bearer token for authenticated Hugind servers |
| `--model` | `HUGIND_MODEL` | First model from `/v1/models` (or `"default"`) | Default model ID |
| `--max-turns` | *(none)* | `25` | Maximum tool-use turns per prompt |

## Supported ACP Methods

* `initialize` — returns `protocolVersion: 1`, `agentCapabilities` (including `mcpCapabilities.http: true`), and `authMethods: []`
* `session/new` — creates a persistent session under `~/.hugind/sessions/acp/` bound to `cwd`, connects to any HTTP `mcpServers` passed by the client (e.g. Desk420's `desk420-browser`), fetches models from `/v1/models` for `configOptions`, and advertises `/compact` and `/clear`
* `session/list` / `session/load` — lists and replays persisted local sessions (and attaches HTTP `mcpServers` on load)
* `session/set_config_option` — switches the session's active `model`
* `session/prompt` — streams `agent_thought_chunk` (Qwen `<think>` & Gemma `<|channel>thought`), `agent_message_chunk`, and `tool_call` updates live; automatically collapses stale `browser_snapshot` outputs in history (keeping the latest 2 full) so long browser workflows stay compact in context
* `session/cancel` — cancels an in-flight turn cleanly (`stopReason: "cancelled"`)
* `session/request_permission` — prompts the client for inline Approve/Deny before executing `bash` commands (browser MCP tools run smoothly under the client's Visual HUD + Take Over supervision)
* Sidebar helpers: `_x.ai/session/rename`, `_x.ai/session/delete`, `_x.ai/session/search`, `_x.ai/session/info`, `_x.ai/auth/info` (`_x.ai/billing` returns `-32601` so clients hide cloud billing UI)

## Built-In Coding Tools

Tools run locally in the session's `cwd` while LLM turns execute on the Hugind server:

* `read_file(path, start_line?, end_line?)` — line-numbered file reads with truncation guards
* `edit_file(path, old_string, new_string)` — exact search-and-replace edits emitting ACP `diff` payloads
* `write_file(path, content)` — creates/overwrites files (auto-creating parent directories) with ACP `diff` payloads
* `list_dir(path?)` — lists directory contents (skipping `.git`, `node_modules`, `target`)
* `grep(pattern, path?)` — recursive case-insensitive text search across project files
* `bash(command, timeout_secs?)` — runs shell commands in `cwd` (gated by `session/request_permission`)
