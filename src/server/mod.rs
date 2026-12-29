use crate::core::config::server::{ApiKeyEntry, ApiKeyRole, ModelRoute};
use crate::engine::request::{Request, ThinkingMarkers};
use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header::AUTHORIZATION},
    response::IntoResponse,
    routing::{get, post},
};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;
use uuid::Uuid;

pub mod engine;
pub mod llm;
pub mod routes;
pub mod state;
pub mod types;

const REQUEST_ID_HEADER: &str = "x-request-id";

#[derive(Debug, Clone)]
pub struct AuthenticatedKey {
    pub id: String,
    pub role: ApiKeyRole,
    pub max_concurrent_requests: Option<usize>,
}

fn build_cors_layer(allowed_origins: &[String]) -> CorsLayer {
    if allowed_origins.iter().any(|o| o == "*") {
        return CorsLayer::permissive();
    }

    if allowed_origins.is_empty() {
        return CorsLayer::new();
    }

    let origins: Vec<HeaderValue> = allowed_origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();

    if origins.is_empty() {
        return CorsLayer::new();
    }

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([
            AUTHORIZATION,
            axum::http::header::CONTENT_TYPE,
            HeaderName::from_static(REQUEST_ID_HEADER),
        ])
}

fn build_app(state: Arc<state::AppState>) -> Router {
    const MAX_REQUEST_BODY_BYTES: usize = 20 * 1024 * 1024; // 20 MiB

    let cors = build_cors_layer(&state.cors_allowed_origins);

    let protected = Router::new()
        .route("/v1/chat/completions", post(routes::chat_completions))
        .route("/v1/models", get(routes::list_models))
        .route("/v1/monitor", get(routes::monitor))
        .route("/v1/state/save", post(routes::save_state))
        .route("/v1/state/idle", post(routes::idle_state))
        .route(
            "/v1/state/:id",
            get(routes::get_state).delete(routes::delete_state),
        )
        .route("/v1/embeddings", post(routes::embeddings))
        .route("/metrics", get(routes::metrics))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    Router::new()
        .route("/healthz", get(routes::healthz))
        .route("/readyz", get(routes::readyz))
        .merge(protected)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            request_context_middleware,
        ))
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .with_state(state)
}

pub async fn run_server(
    engine_tx: mpsc::Sender<Request>,
    kv_manager: Arc<crate::engine::kv_cache::KvCacheManager>,
    engine_stats: Arc<parking_lot::RwLock<crate::engine::EngineStats>>,
    model: Arc<crate::llm::model::Model>,
    model_name: Option<String>,
    config_name: Option<String>,
    config_path: Option<PathBuf>,
    embeddings_enabled: bool,
    enable_thinking_default: bool,
    thinking_budget_tokens_default: Option<u32>,
    sampling_defaults: crate::llm::sampling::SamplingConfig,
    system_prompt: Option<String>,
    host: String,
    port: u16,
    api_key: Option<String>,
    api_keys: Vec<ApiKeyEntry>,
    cors_allowed_origins: Vec<String>,
    request_timeout: Option<Duration>,
    audit_log_path: Option<PathBuf>,
    max_concurrent_per_key: Option<usize>,
    model_routes: Vec<ModelRoute>,
    engine_ready: Arc<AtomicBool>,
    thinking_markers: ThinkingMarkers,
) {
    let state = Arc::new(state::AppState {
        engine_tx,
        kv_manager,
        engine_stats,
        model,
        model_name,
        config_name,
        config_path,
        api_key: Arc::new(parking_lot::RwLock::new(api_key)),
        api_keys: Arc::new(parking_lot::RwLock::new(api_keys)),
        cors_allowed_origins,
        request_timeout,
        audit_log_path,
        max_concurrent_per_key,
        key_inflight: Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
        model_routes,
        proxy_client: reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new()),
        engine_ready,
        metrics: Arc::new(state::ServerMetrics::default()),
        embeddings_enabled,
        enable_thinking_default,
        thinking_budget_tokens_default,
        sampling_defaults,
        system_prompt,
        thinking_markers,
    });

    #[cfg(unix)]
    {
        let reload_state = state.clone();
        tokio::spawn(async move {
            if let Ok(mut sighup) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            {
                while sighup.recv().await.is_some() {
                    match reload_api_keys_from_config(&reload_state) {
                        Ok(count) => println!("Reloaded API keys on SIGHUP ({} named keys)", count),
                        Err(e) => eprintln!("Failed to reload API keys on SIGHUP: {}", e),
                    }
                }
            }
        });
    }

    let app = build_app(state);

    let addr = format!("{}:{}", host, port);
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("Failed to bind to {}: {}", addr, e);
            eprintln!("Is another instance already running on this port?");
            return;
        }
    };

    match listener.local_addr() {
        Ok(local_addr) => println!("Server listening on {}", local_addr),
        Err(e) => eprintln!("Server bound, but failed to read local addr: {}", e),
    }

    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        eprintln!("Server error: {}", e);
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => println!("Received SIGINT, shutting down gracefully..."),
        _ = terminate => println!("Received SIGTERM, shutting down gracefully..."),
    }
}

pub fn reload_api_keys_from_config(state: &state::AppState) -> anyhow::Result<usize> {
    let Some(path) = &state.config_path else {
        anyhow::bail!("No config_path set on server state");
    };
    let cfg = crate::core::config::loader::ConfigLoader::load_server_config(path)?;
    let count = cfg.api_keys.len();
    *state.api_key.write() = cfg.api_key;
    *state.api_keys.write() = cfg.api_keys;
    Ok(count)
}

fn is_admin_path(path: &str) -> bool {
    path == "/metrics" || path == "/v1/monitor" || path.starts_with("/v1/state")
}

async fn auth_middleware(
    axum::extract::State(state): axum::extract::State<Arc<state::AppState>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let auth_result = {
        let legacy_key = state.api_key.read();
        let keys = state.api_keys.read();
        if legacy_key.is_none() && keys.is_empty() {
            None
        } else {
            Some(authenticate_request(
                req.headers(),
                legacy_key.as_deref(),
                &keys,
            ))
        }
    };

    if let Some(res) = auth_result {
        let auth = match res {
            Ok(auth) => auth,
            Err(message) => return (StatusCode::UNAUTHORIZED, message).into_response(),
        };

        if is_admin_path(req.uri().path()) && auth.role != ApiKeyRole::Admin {
            return (
                StatusCode::FORBIDDEN,
                "Admin API key role required for this endpoint",
            )
                .into_response();
        }

        req.extensions_mut().insert(auth);
    }
    next.run(req).await
}

async fn request_context_middleware(
    axum::extract::State(state): axum::extract::State<Arc<state::AppState>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let start = Instant::now();
    let method = req.method().to_string();
    let path = req.uri().path().to_string();

    let request_id = req
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    if let Ok(header_val) = HeaderValue::from_str(&request_id) {
        req.headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), header_val);
    }

    let key_id_from_auth = {
        let legacy_key = state.api_key.read();
        let keys = state.api_keys.read();
        if legacy_key.is_some() || !keys.is_empty() {
            authenticate_request(req.headers(), legacy_key.as_deref(), &keys)
                .ok()
                .map(|a| a.id)
        } else {
            None
        }
    };

    state
        .metrics
        .http_requests_total
        .fetch_add(1, Ordering::Relaxed);
    state
        .metrics
        .http_requests_inflight
        .fetch_add(1, Ordering::Relaxed);

    let mut resp = next.run(req).await;

    state
        .metrics
        .http_requests_inflight
        .fetch_sub(1, Ordering::Relaxed);
    if resp.status().is_server_error() {
        state
            .metrics
            .http_requests_errors_total
            .fetch_add(1, Ordering::Relaxed);
    }

    if let Ok(header_val) = HeaderValue::from_str(&request_id) {
        resp.headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), header_val);
    }

    if let Some(ref audit_path) = state.audit_log_path {
        let entry = serde_json::json!({
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "request_id": request_id,
            "key_id": key_id_from_auth,
            "method": method,
            "path": path,
            "status": resp.status().as_u16(),
            "latency_ms": start.elapsed().as_millis() as u64,
        });
        if let Some(parent) = audit_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(audit_path)
        {
            let _ = writeln!(file, "{}", entry);
        }
    }

    resp
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

fn extract_bearer_token(headers: &HeaderMap) -> Result<&str, &'static str> {
    let auth_header = headers
        .get(AUTHORIZATION)
        .ok_or("Missing Authorization Header")?;
    let auth_str = auth_header
        .to_str()
        .map_err(|_| "Invalid Authorization Header Encoding")?;
    if !auth_str.starts_with("Bearer ") {
        return Err("Invalid Authorization Header Format. Expected 'Bearer <key>'");
    }
    Ok(&auth_str[7..])
}

fn authenticate_request(
    headers: &HeaderMap,
    legacy_key: Option<&str>,
    api_keys: &[ApiKeyEntry],
) -> Result<AuthenticatedKey, &'static str> {
    let token = extract_bearer_token(headers)?.as_bytes();

    for entry in api_keys {
        if constant_time_eq(token, entry.key.as_bytes()) {
            return Ok(AuthenticatedKey {
                id: entry.id.clone(),
                role: entry.role,
                max_concurrent_requests: entry.max_concurrent_requests,
            });
        }
    }

    if let Some(expected_key) = legacy_key {
        if constant_time_eq(token, expected_key.as_bytes()) {
            return Ok(AuthenticatedKey {
                id: "default".to_string(),
                role: ApiKeyRole::Admin,
                max_concurrent_requests: None,
            });
        }
    }

    Err("Invalid API Key")
}

#[cfg(test)]
fn validate_bearer_auth(headers: &HeaderMap, expected_key: &str) -> Result<(), &'static str> {
    authenticate_request(headers, Some(expected_key), &[]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::{build_app, validate_bearer_auth};
    use crate::core::config::server::{ApiKeyEntry, ApiKeyRole};
    use crate::engine::EngineStats;
    use crate::engine::kv_cache::KvCacheManager;
    use crate::engine::request::ThinkingMarkers;
    use crate::llm::model::Model;
    use crate::llm::sampling::SamplingConfig;
    use crate::server::state::{AppState, ServerMetrics};
    use axum::body::{Body, to_bytes};
    use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header::AUTHORIZATION};
    use parking_lot::RwLock;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use tower::ServiceExt;

    fn make_state(api_key: Option<&str>) -> Arc<AppState> {
        let (engine_tx, _engine_rx) = tokio::sync::mpsc::channel(8);
        Arc::new(AppState {
            engine_tx,
            kv_manager: Arc::new(KvCacheManager::new(false)),
            engine_stats: Arc::new(RwLock::new(EngineStats::default())),
            model: Arc::new(Model::dummy()),
            model_name: Some("test-model".to_string()),
            config_name: Some("test-config".to_string()),
            config_path: None,
            api_key: Arc::new(parking_lot::RwLock::new(api_key.map(|v| v.to_string()))),
            api_keys: Arc::new(parking_lot::RwLock::new(Vec::new())),
            cors_allowed_origins: Vec::new(),
            request_timeout: None,
            audit_log_path: None,
            max_concurrent_per_key: None,
            key_inflight: Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            model_routes: Vec::new(),
            proxy_client: reqwest::Client::new(),
            engine_ready: Arc::new(AtomicBool::new(true)),
            metrics: Arc::new(ServerMetrics::default()),
            embeddings_enabled: false,
            enable_thinking_default: false,
            thinking_budget_tokens_default: None,
            sampling_defaults: SamplingConfig::default(),
            system_prompt: None,
            thinking_markers: ThinkingMarkers::default(),
        })
    }

    async fn body_text(resp: axum::response::Response) -> String {
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        String::from_utf8_lossy(&bytes).to_string()
    }

    #[test]
    fn validate_bearer_auth_accepts_valid_token() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
        assert!(validate_bearer_auth(&headers, "secret").is_ok());
    }

    #[test]
    fn validate_bearer_auth_rejects_missing_header() {
        let headers = HeaderMap::new();
        let err = validate_bearer_auth(&headers, "secret").expect_err("should fail");
        assert_eq!(err, "Missing Authorization Header");
    }

    #[test]
    fn validate_bearer_auth_rejects_malformed_header() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Token secret"));
        let err = validate_bearer_auth(&headers, "secret").expect_err("should fail");
        assert_eq!(
            err,
            "Invalid Authorization Header Format. Expected 'Bearer <key>'"
        );
    }

    #[test]
    fn validate_bearer_auth_rejects_wrong_key() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer nope"));
        let err = validate_bearer_auth(&headers, "secret").expect_err("should fail");
        assert_eq!(err, "Invalid API Key");
    }

    #[test]
    fn validate_bearer_auth_rejects_non_utf8_encoding() {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_bytes(b"Bearer \xFF").expect("header bytes"),
        );
        let err = validate_bearer_auth(&headers, "secret").expect_err("should fail");
        assert_eq!(err, "Invalid Authorization Header Encoding");
    }

    #[tokio::test]
    async fn router_allows_requests_when_api_key_is_not_configured() {
        let app = build_app(make_state(None));
        let req = Request::builder()
            .uri("/v1/models")
            .method("GET")
            .body(Body::empty())
            .expect("request");
        let resp = app.oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().contains_key("x-request-id"));
    }

    #[tokio::test]
    async fn router_rejects_missing_auth_header_when_api_key_is_configured() {
        let app = build_app(make_state(Some("secret")));
        let req = Request::builder()
            .uri("/v1/models")
            .method("GET")
            .body(Body::empty())
            .expect("request");
        let resp = app.oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let body = body_text(resp).await;
        assert!(body.contains("Missing Authorization Header"));
    }

    #[tokio::test]
    async fn router_rejects_invalid_bearer_token() {
        let app = build_app(make_state(Some("secret")));
        let req = Request::builder()
            .uri("/v1/models")
            .method("GET")
            .header(AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .expect("request");
        let resp = app.oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let body = body_text(resp).await;
        assert!(body.contains("Invalid API Key"));
    }

    #[tokio::test]
    async fn router_accepts_valid_bearer_token() {
        let app = build_app(make_state(Some("secret")));
        let req = Request::builder()
            .uri("/v1/models")
            .method("GET")
            .header(AUTHORIZATION, "Bearer secret")
            .body(Body::empty())
            .expect("request");
        let resp = app.oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn router_applies_auth_before_chat_handler() {
        let app = build_app(make_state(Some("secret")));
        let req = Request::builder()
            .uri("/v1/chat/completions")
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"model":"test","messages":[{"role":"user","content":"hi"}]}"#,
            ))
            .expect("request");
        let resp = app.oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn router_reaches_chat_handler_when_authorized() {
        let app = build_app(make_state(Some("secret")));
        let req = Request::builder()
            .uri("/v1/chat/completions")
            .method("POST")
            .header(AUTHORIZATION, "Bearer secret")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"model":"test","messages":[]}"#))
            .expect("request");
        let resp = app.oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(body.contains("Messages cannot be empty"));
    }

    #[tokio::test]
    async fn healthz_and_readyz_bypass_auth_and_reflect_engine_readiness() {
        let mut state = (*make_state(Some("secret"))).clone();
        state.engine_ready = Arc::new(AtomicBool::new(false));
        let ready_flag = state.engine_ready.clone();
        let app = build_app(Arc::new(state));

        let health_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .method("GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);

        let not_ready_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .method("GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_ready_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        ready_flag.store(true, std::sync::atomic::Ordering::Release);
        let ready_resp = app
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .method("GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn multi_key_rbac_blocks_inference_key_on_admin_endpoints() {
        let state = make_state(None);
        *state.api_keys.write() = vec![
            ApiKeyEntry {
                id: "app-client".to_string(),
                key: "inf-key".to_string(),
                role: ApiKeyRole::Inference,
                max_concurrent_requests: None,
            },
            ApiKeyEntry {
                id: "ops-admin".to_string(),
                key: "adm-key".to_string(),
                role: ApiKeyRole::Admin,
                max_concurrent_requests: None,
            },
        ];
        let app = build_app(state);

        let ok_models = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/models")
                    .header(AUTHORIZATION, "Bearer inf-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_models.status(), StatusCode::OK);

        let forbidden_metrics = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .header(AUTHORIZATION, "Bearer inf-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden_metrics.status(), StatusCode::FORBIDDEN);

        let ok_metrics = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .header(AUTHORIZATION, "Bearer adm-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_metrics.status(), StatusCode::OK);
        let text = body_text(ok_metrics).await;
        assert!(text.contains("hugind_ready 1"));
        assert!(text.contains("hugind_http_requests_total"));
    }

    #[tokio::test]
    async fn audit_log_records_jsonl_without_prompt_body() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");

        let mut state = (*make_state(None)).clone();
        state.audit_log_path = Some(audit_path.clone());
        let app = build_app(Arc::new(state));

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/models")
                    .header("x-request-id", "req-test-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok()),
            Some("req-test-123")
        );

        let content = std::fs::read_to_string(&audit_path).unwrap();
        let line: serde_json::Value = serde_json::from_str(content.trim()).unwrap();
        assert_eq!(line["request_id"], "req-test-123");
        assert_eq!(line["path"], "/v1/models");
        assert_eq!(line["status"], 200);
    }

    #[tokio::test]
    async fn reload_api_keys_revokes_old_and_accepts_new_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dummy.gguf"), b"").unwrap();
        let cfg_path = dir.path().join("server.yml");
        std::fs::write(
            &cfg_path,
            "server:\n  api_keys:\n    - id: alice\n      key: old-secret\n      role: inference\nmodel:\n  path: dummy.gguf\n",
        )
        .unwrap();

        let mut state_val = (*make_state(None)).clone();
        state_val.config_path = Some(cfg_path.clone());
        let state = Arc::new(state_val);
        assert_eq!(super::reload_api_keys_from_config(&state).unwrap(), 1);

        let app = build_app(state.clone());
        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/models")
                    .header(AUTHORIZATION, "Bearer old-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);

        // Rotate key in config and hot-reload
        std::fs::write(
            &cfg_path,
            "server:\n  api_keys:\n    - id: bob\n      key: new-secret\n      role: inference\nmodel:\n  path: dummy.gguf\n",
        )
        .unwrap();
        assert_eq!(super::reload_api_keys_from_config(&state).unwrap(), 1);

        let r_old = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/models")
                    .header(AUTHORIZATION, "Bearer old-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_old.status(), StatusCode::UNAUTHORIZED);

        let r_new = app
            .oneshot(
                Request::builder()
                    .uri("/v1/models")
                    .header(AUTHORIZATION, "Bearer new-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_new.status(), StatusCode::OK);
    }
}
