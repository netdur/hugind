use crate::core::config::server::{ApiKeyEntry, ModelRoute};
use crate::engine::EngineStats;
use crate::engine::request::{Request, ThinkingMarkers};
use crate::llm::sampling::SamplingConfig;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Default)]
pub struct ServerMetrics {
    pub http_requests_total: AtomicU64,
    pub http_requests_inflight: AtomicU64,
    pub http_requests_errors_total: AtomicU64,
    pub engine_queue_rejected_total: AtomicU64,
    pub client_disconnects_total: AtomicU64,
    pub rate_limited_total: AtomicU64,
    pub prompt_tokens_total: AtomicU64,
    pub completion_tokens_total: AtomicU64,
}

#[derive(Clone)]
pub struct AppState {
    pub engine_tx: mpsc::Sender<Request>,
    pub kv_manager: Arc<crate::engine::kv_cache::KvCacheManager>,
    pub engine_stats: Arc<RwLock<EngineStats>>,
    pub model: Arc<crate::llm::model::Model>,
    pub model_name: Option<String>,
    pub config_name: Option<String>,
    pub config_path: Option<PathBuf>,
    pub api_key: Arc<RwLock<Option<String>>>,
    pub api_keys: Arc<RwLock<Vec<ApiKeyEntry>>>,
    pub cors_allowed_origins: Vec<String>,
    pub request_timeout: Option<Duration>,
    pub audit_log_path: Option<PathBuf>,
    pub max_concurrent_per_key: Option<usize>,
    pub key_inflight: Arc<Mutex<HashMap<String, usize>>>,
    pub model_routes: Vec<ModelRoute>,
    pub proxy_client: reqwest::Client,
    pub engine_ready: Arc<AtomicBool>,
    pub metrics: Arc<ServerMetrics>,
    pub embeddings_enabled: bool,
    pub enable_thinking_default: bool,
    pub thinking_budget_tokens_default: Option<u32>,
    pub sampling_defaults: SamplingConfig,
    pub system_prompt: Option<String>,
    pub thinking_markers: ThinkingMarkers,
}
