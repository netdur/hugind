# Hugind Enterprise Server Roadmap (On-Prem / Self-Hosted)

Notes and implementation checklist for running `hugind` as a production on-prem enterprise inference server (not public cloud SaaS).

---

## 1. Production Deployment & Lifecycle

- [x] **CUDA build feature (`Cargo.toml`)** — Forward `cuda = ["llama-cpp/cuda"]` for Linux/NVIDIA builds *(needs Linux + CUDA verification)*.
- [x] **Linux `systemd` service unit (`deploy/hugind.service`)** — Hardened unit file with `Restart=on-failure`, `TimeoutStopSec`, and environment config *(needs Linux verification)*.
- [x] **Graceful shutdown & request draining** — Handle `SIGTERM` and `SIGINT` in `axum::serve(...).with_graceful_shutdown(...)` so active requests finish cleanly instead of aborting mid-stream.
- [x] **Unauthenticated health & readiness probes** —
  - `GET /healthz`: liveness probe (`200 OK` when HTTP server is up).
  - `GET /readyz`: readiness probe (`200 OK` once model & engine finish loading, `503 Service Unavailable` while initializing or failed).
- [x] **Client-disconnect cancellation** — Automatically set `Request::cancel_flag` when an HTTP client disconnects or a stream drops, freeing GPU slots immediately.
- [x] **Queue backpressure & request timeouts** — Return `503 Service Unavailable` when the engine queue is full (`try_send`) and enforce configurable `request_timeout_secs` (`504 Gateway Timeout`).
- [ ] **Linux release artifacts & Docker image** — CI / release packaging for `linux-x86_64` (CPU + CUDA) alongside macOS Homebrew.

---

## 2. Security, Access Control & Compliance

- [x] **Configurable CORS** — Replace hardcoded `CorsLayer::permissive()` with `server.cors_allowed_origins` (`[]` = no permissive wildcard, `["*"]` = permissive, or explicit origin list).
- [x] **Multiple named API keys & RBAC** — Support `server.api_keys` (`id`, `key`, `role: inference | admin`) alongside legacy single `server.api_key` (treated as `admin`), with constant-time comparison. `inference` keys can access `/v1/chat/completions`, `/v1/embeddings`, `/v1/models`; `admin` keys can also access `/v1/monitor`, `/v1/state/*`, `/metrics`.
- [x] **Request ID propagation (`X-Request-Id`)** — Honor incoming `X-Request-Id` or generate a UUIDv4, returning it on every response.
- [x] **Structured JSONL audit logging** — Optional `server.audit_log_path` recording `timestamp`, `request_id`, `key_id`, `method`, `path`, `status`, and `latency_ms` (prompt/response bodies excluded by default for HIPAA/SOC2 privacy).
- [x] **Tenant-isolated sessions (`X-Session-ID`)** — Automatically namespace `X-Session-ID` and `X-Parent-ID` by authenticated `key_id` (`{key_id}::{session_id}`) so keys cannot collide or read each other's KV cache state.
- [x] **Per-key concurrency limits** — Enforce `server.max_concurrent_per_key` and per-key `api_keys[*].max_concurrent_requests` with `429 Too Many Requests` (`rate_limit_exceeded`) and automatic slot release on disconnect.
- [x] **Disk KV cache governance (policy & TTL)** — Support `server.disable_disk_cache` and `server.disk_cache_ttl_secs` to prevent disk retention or expire stale disk state files *(max disk quota and encryption-at-rest still pending)*.
- [ ] **Native TLS / mTLS** — Optional built-in TLS termination (or documented nginx/Caddy reverse-proxy config).
- [x] **Hot-reload API keys without restart** — Reload `server.api_keys` and `server.api_key` live on `SIGHUP` (`kill -HUP <pid>`) with zero dropped connections.

---

## 3. Observability

- [x] **Prometheus `/metrics` endpoint** — Expose standard Prometheus text exposition metrics (`hugind_ready`, `hugind_http_requests_total`, `hugind_http_requests_inflight`, `hugind_requests_processing`, `hugind_requests_waiting`, `hugind_slots_active`, `hugind_slots_total`, `hugind_tokens_per_sec_total`, `hugind_kv_cache_vram_sessions`, `hugind_kv_cache_ram_sessions`, `hugind_kv_cache_ram_bytes`).
- [ ] **Structured JSON application logs** — Route all `println!`/`eprintln!` through `tracing` with optional JSON output format.

---

## 4. Multi-Model, Hardware Scale & OpenAI API Parity

- [ ] **Wire remaining `config.yml` fields** — Wire `devices`, `tensor_buft_overrides`, `kv_overrides`, `fit`, `lora`, `multimodal.image_min_tokens`/`image_max_tokens`, and `advanced.numa` in `src/cli/server.rs`.
- [x] **Single-endpoint multi-model router** — Route by `model` name via `server.model_routes` (`model`, `upstream_url`, optional `api_key`) on one port, including SSE streaming, scoped `X-Session-ID`, and unified `/v1/models` listing.
- [x] **OpenAI `tools` / `tool_calls` & `usage` telemetry** — Server-side OpenAI `tools` / `tool_calls` (streaming & non-streaming), real `usage` token counts (`prompt_tokens`, `completion_tokens`, `total_tokens`), `stream_options: { include_usage: true }`, and Prometheus token/rate-limit counters *(named `tool_choice` and `json_schema` still pending)*.
