# Server Configuration (`config.yml`)

This document describes Hugind server config parsing as implemented in
`src/core/config/loader.rs` and `src/core/config/server.rs`.

## File Location

Config files are written by `hugind config init` to `~/.hugind/configs/<name>.yml`.

## Top-Level Sections

1. `server`
2. `model`
3. `context`
4. `multimodal`
5. `sampling`
6. `lora`
7. `fit`
8. `quantize`
9. `advanced`

The base template is in `src/resources/config.yml`.

## `server` Section

1. `host` (default `0.0.0.0`)
2. `port` (default `8080`)
3. `api_key` (optional legacy single bearer token; treated as `admin`)
4. `api_keys` (optional list of named keys with RBAC and concurrency overrides):
   - `id` (string, required): key identifier used in audit logs and session namespacing
   - `key` (string, required): bearer token value (compared in constant time)
   - `role` (`inference` | `admin`, default `inference`): `inference` keys access `/v1/chat/completions`, `/v1/embeddings`, `/v1/models`; `admin` keys also access `/v1/monitor`, `/v1/state/*`, `/metrics`
   - `max_concurrent_requests` (optional usize): per-key concurrency override
5. `cors_allowed_origins` (optional list of strings; default `[]` = no permissive wildcard, `["*"]` = permissive, or explicit origins)
6. `request_timeout_secs` (optional u64; returns `504 Gateway Timeout` when exceeded)
7. `audit_log_path` (optional path; writes JSONL audit records without prompt/response bodies)
8. `max_concurrent_per_key` (optional usize; default concurrent request limit per API key, returning `429 Too Many Requests` when exceeded)
9. `disable_disk_cache` (boolish; default `false`; when `true`, prevents any KV cache state from being written to disk)
10. `disk_cache_ttl_secs` (optional u64; expires and deletes stale disk KV cache files older than TTL)
11. `max_slots` (defaults to `context.seq_max`)
12. `system_prompt` (default `"You are a helpful assistant."`)
13. `system_prompt_file` (optional path; errors if unreadable)
14. `embeddings` (boolish; default `false`)
15. `session_home` (optional path; defaults to `~/.hugind/sessions`)
16. `unified_memory_mode` (boolish; default `false`)
17. `verbose` (boolish; default `false`)
18. `enable_thinking_default` (boolish; default `false`)
19. `thinking_budget_tokens` (optional u32; null = no cap)

### Enterprise `server` Example

```yaml
server:
  host: "0.0.0.0"
  port: 8080
  disable_disk_cache: true
  disk_cache_ttl_secs: 3600
  max_concurrent_per_key: 2
  request_timeout_secs: 180
  audit_log_path: "/var/log/hugind/audit.jsonl"
  cors_allowed_origins:
    - "https://internal.company.com"
  api_keys:
    - id: "eng-alice"
      key: "sk-..."
      role: "inference"
      max_concurrent_requests: 4
    - id: "ops-admin"
      key: "sk-..."
      role: "admin"
```

## `model` Section

1. `path` (model `.gguf` path)
2. `name` (optional public model name)
3. `mmproj_path` (optional vision projector path)
4. Model params: `gpu_layers`, `split_mode`, `main_gpu`, `tensor_split`,
   `use_mmap`, `use_mlock`, etc.

Notes:
- `gpu_layers` also accepts alias `n_gpu_layers`.
- Relative paths resolved relative to the config file directory.
- `~` in paths is expanded to home directory.

## `context` Section

1. `size` (`n_ctx`)
2. `batch_size` (`n_batch`)
3. `ubatch_size` (`n_ubatch`)
4. `seq_max` (`n_seq_max`)
5. `threads` / `threads_batch`
6. Attention/rope/pooling options
7. KV cache settings (`cache_type_k`, `cache_type_v`, `offload_kqv`, etc.)

Notes:
- `flash_attention: true` auto-sets `flash_attn_type` to `on`.
- For vision models, low `batch_size` is auto-raised to `8192`.

## `fit` Section

1. `enabled` (default `false`)
2. `target_mib` (per-device memory targets in MiB)
3. `min_ctx` (minimum context size when fitting)

When enabled, the engine adjusts context size at startup to fit available memory.

## Other Sections

`multimodal`, `sampling`, `lora`, `quantize`, `advanced` map directly to
structs in `src/core/config/server.rs`. See `src/resources/config.yml` for
the full key set with defaults.

## Boolish Parsing

For boolish fields, Hugind accepts booleans and common strings:
- true: `true`, `on`, `yes`, `enabled`, `1`
- false: `false`, `off`, `no`, `disabled`, `0`

Unrecognized values produce a warning.

## Hardware Auto-Configuration

`hugind config init` detects hardware and auto-configures:
- GPU layers (99 for NVIDIA/Apple Silicon, 0 for CPU-only)
- Flash attention (enabled for NVIDIA)
- KV offload (enabled when GPU available)
- Thread count (optimized for CPU architecture)
- Unified memory mode (enabled for Apple Silicon)
