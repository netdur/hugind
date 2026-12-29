pub mod http_mcp;
pub mod stream;
pub mod tools;

use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};

use crate::shared::paths;

#[derive(Debug, Clone)]
pub struct AcpConfig {
    /// Base URL of the Hugind server (local or centralized), e.g. http://127.0.0.1:8080/v1
    pub server_url: String,
    /// Optional Bearer API key for centralized / enterprise Hugind servers
    pub api_key: Option<String>,
    /// Default model ID to use (if None, fetched from /v1/models or "default")
    pub model: Option<String>,
    /// Maximum agentic turns per prompt
    pub max_turns: usize,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            server_url: std::env::var("HUGIND_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8080/v1".to_string()),
            api_key: std::env::var("HUGIND_API_KEY").ok(),
            model: std::env::var("HUGIND_MODEL").ok(),
            max_turns: 25,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSession {
    session_id: String,
    cwd: String,
    title: String,
    updated_at: String,
    model: String,
    /// Conversation history in OpenAI message format (thinking blocks stripped).
    messages: Vec<JsonValue>,
}

#[derive(Clone)]
struct Outbox {
    tx: mpsc::UnboundedSender<JsonValue>,
}

impl Outbox {
    fn send(&self, msg: JsonValue) {
        let _ = self.tx.send(msg);
    }

    fn send_result(&self, id: JsonValue, result: JsonValue) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }));
    }

    fn send_error(&self, id: JsonValue, code: i64, message: impl Into<String>) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message.into(),
            },
        }));
    }

    fn send_session_update(&self, session_id: &str, update: JsonValue) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update,
            },
        }));
    }
}

struct AcpState {
    config: AcpConfig,
    http: reqwest::Client,
    outbox: Outbox,
    sessions: AsyncMutex<HashMap<String, PersistedSession>>,
    session_mcps: AsyncMutex<HashMap<String, Arc<http_mcp::SessionMcpHub>>>,
    active_cancels: AsyncMutex<HashMap<String, Arc<AtomicBool>>>,
    pending_client_requests: AsyncMutex<HashMap<i64, oneshot::Sender<JsonValue>>>,
    next_client_req_id: AtomicI64,
    available_models: AsyncMutex<Vec<String>>,
}

impl AcpState {
    async fn refresh_models(&self) -> Vec<String> {
        let url = format!("{}/models", self.config.server_url.trim_end_matches('/'));
        let mut req = self.http.get(&url);
        if let Some(key) = &self.config.api_key {
            if !key.trim().is_empty() {
                req = req.bearer_auth(key.trim());
            }
        }
        let mut models = Vec::new();
        if let Ok(resp) = req.timeout(std::time::Duration::from_secs(3)).send().await {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<JsonValue>().await {
                    if let Some(arr) = val.get("data").and_then(|v| v.as_array()) {
                        for item in arr {
                            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                                if !id.is_empty() {
                                    models.push(id.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        if models.is_empty() {
            models.push(
                self.config
                    .model
                    .clone()
                    .unwrap_or_else(|| "default".to_string()),
            );
        }
        *self.available_models.lock().await = models.clone();
        models
    }

    async fn config_options_for(&self, current_model: &str) -> JsonValue {
        let models = {
            let guard = self.available_models.lock().await;
            if guard.is_empty() {
                drop(guard);
                self.refresh_models().await
            } else {
                guard.clone()
            }
        };

        let mut opts: Vec<JsonValue> = models
            .iter()
            .map(|m| json!({ "value": m, "name": m }))
            .collect();
        if !models.iter().any(|m| m == current_model) {
            opts.insert(0, json!({ "value": current_model, "name": current_model }));
        }

        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": current_model,
                "options": opts,
            }
        ])
    }

    async fn request_permission(
        &self,
        session_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        title: &str,
        args: &JsonValue,
    ) -> bool {
        let req_id = self.next_client_req_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending_client_requests.lock().await.insert(req_id, tx);

        let raw_input = if tool_name == "bash" {
            json!({
                "variant": "Bash",
                "command": args.get("command").and_then(|v| v.as_str()).unwrap_or(""),
                "description": title,
            })
        } else {
            args.clone()
        };

        self.outbox.send(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": tool_call_id,
                    "kind": tools::tool_kind(tool_name),
                    "title": title,
                    "rawInput": raw_input,
                },
                "options": [
                    { "optionId": "allow-once", "kind": "allow_once", "name": "Yes, proceed" },
                    { "optionId": "reject-once", "kind": "reject_once", "name": "No, reject" },
                ],
            }
        }));

        match tokio::time::timeout(std::time::Duration::from_secs(600), rx).await {
            Ok(Ok(resp)) => {
                let option_id = resp
                    .get("result")
                    .and_then(|r| r.get("outcome"))
                    .and_then(|o| o.get("optionId"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("reject-once");
                option_id.starts_with("allow")
            }
            _ => {
                self.pending_client_requests.lock().await.remove(&req_id);
                false
            }
        }
    }
}

fn acp_sessions_dir() -> PathBuf {
    paths::sessions_dir().join("acp")
}

fn load_persisted_sessions() -> HashMap<String, PersistedSession> {
    let dir = acp_sessions_dir();
    let mut map = HashMap::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&p) {
            if let Ok(sess) = serde_json::from_str::<PersistedSession>(&content) {
                map.insert(sess.session_id.clone(), sess);
            }
        }
    }
    map
}

fn save_persisted_session(sess: &PersistedSession) {
    let dir = acp_sessions_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{}.json", sanitize_id(&sess.session_id)));
    if let Ok(text) = serde_json::to_string_pretty(sess) {
        let _ = std::fs::write(path, text);
    }
}

fn delete_persisted_session(session_id: &str) {
    let path = acp_sessions_dir().join(format!("{}.json", sanitize_id(session_id)));
    let _ = std::fs::remove_file(path);
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn build_coding_system_prompt(cwd: &str) -> String {
    let mut prompt = format!(
        "You are Hugind, an expert local coding assistant working in `{}`.\n\
         Use the provided tools to inspect the project, edit files surgically with `edit_file`, \
         create new files with `write_file`, search with `grep`/`list_dir`, and verify changes with `bash`.\n\
         Always read a file before editing it. Keep edits clean and minimal. \
         When building or modifying web apps, verify the build succeeds before finishing.",
        cwd
    );

    let agents_md = Path::new(cwd).join("AGENTS.md");
    if let Ok(content) = std::fs::read_to_string(&agents_md) {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            let cap = crate::core::runtime::util::truncate_utf8_prefix(trimmed, 6000);
            prompt.push_str("\n\n## Project Guidelines (AGENTS.md)\n\n");
            prompt.push_str(cap);
        }
    }

    prompt
}

/// Run the Hugind ACP JSON-RPC 2.0 server on stdin/stdout.
pub async fn run(config: AcpConfig) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<JsonValue>();
    let writer_task = tokio::spawn(async move {
        let mut writer = BufWriter::new(io::stdout());
        while let Some(msg) = rx.recv().await {
            let line = serde_json::to_string(&msg).unwrap_or_else(|_| "{}".to_string());
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.write_all(b"\n").await.is_err() {
                break;
            }
            let _ = writer.flush().await;
        }
    });

    let http = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let state = Arc::new(AcpState {
        config,
        http,
        outbox: Outbox { tx },
        sessions: AsyncMutex::new(load_persisted_sessions()),
        session_mcps: AsyncMutex::new(HashMap::new()),
        active_cancels: AsyncMutex::new(HashMap::new()),
        pending_client_requests: AsyncMutex::new(HashMap::new()),
        next_client_req_id: AtomicI64::new(1000),
        available_models: AsyncMutex::new(Vec::new()),
    });

    let stdin = BufReader::new(io::stdin());
    let mut lines = stdin.lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: JsonValue = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // Client response to one of our agent-to-client requests (e.g. session/request_permission)
        if msg.get("method").is_none() {
            if let Some(id_num) = msg.get("id").and_then(|v| v.as_i64()) {
                if let Some(tx) = state.pending_client_requests.lock().await.remove(&id_num) {
                    let _ = tx.send(msg);
                }
            }
            continue;
        }

        let method = msg
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let req_id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        handle_message(state.clone(), method, req_id, params).await;
    }

    // Cancel any in-flight turns when stdin closes (client disconnect / shutdown)
    {
        let cancels = state.active_cancels.lock().await;
        for flag in cancels.values() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    drop(state);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), writer_task).await;
    Ok(())
}

async fn handle_message(
    state: Arc<AcpState>,
    method: String,
    req_id: Option<JsonValue>,
    params: JsonValue,
) {
    match method.as_str() {
        "initialize" => {
            let _ = state.refresh_models().await;
            if let Some(id) = req_id {
                state.outbox.send_result(
                    id,
                    json!({
                        "protocolVersion": 1,
                        "agentInfo": {
                            "name": "hugind",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "agentCapabilities": {
                            "loadSession": true,
                            "promptCapabilities": {
                                "image": false,
                                "audio": false,
                                "embeddedContext": true,
                            },
                            "mcpCapabilities": { "http": true, "sse": false },
                            "sessionCapabilities": { "list": {}, "resume": {}, "close": {} },
                        },
                        "authMethods": [],
                    }),
                );
            }
        }

        "session/list" => {
            let sessions = state.sessions.lock().await;
            let mut items: Vec<&PersistedSession> = sessions.values().collect();
            items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            let list: Vec<JsonValue> = items
                .into_iter()
                .map(|s| {
                    json!({
                        "sessionId": s.session_id,
                        "cwd": s.cwd,
                        "title": s.title,
                        "updatedAt": s.updated_at,
                    })
                })
                .collect();
            if let Some(id) = req_id {
                state.outbox.send_result(id, json!({ "sessions": list }));
            }
        }

        "session/new" => {
            let cwd = params
                .get("cwd")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| {
                    std::env::current_dir()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| ".".to_string())
                });

            let models = state.refresh_models().await;
            let default_model = state
                .config
                .model
                .clone()
                .unwrap_or_else(|| models.first().cloned().unwrap_or_else(|| "default".to_string()));

            let sid = format!("hugind-{}", uuid::Uuid::new_v4());
            let sess = PersistedSession {
                session_id: sid.clone(),
                cwd,
                title: "New conversation".to_string(),
                updated_at: Utc::now().to_rfc3339(),
                model: default_model.clone(),
                messages: Vec::new(),
            };
            save_persisted_session(&sess);
            state.sessions.lock().await.insert(sid.clone(), sess);

            let mcp_specs = http_mcp::parse_acp_mcp_servers(&params);
            if !mcp_specs.is_empty() {
                let hub = http_mcp::SessionMcpHub::connect(mcp_specs, state.http.clone()).await;
                state
                    .session_mcps
                    .lock()
                    .await
                    .insert(sid.clone(), Arc::new(hub));
            }

            let config_options = state.config_options_for(&default_model).await;
            if let Some(id) = req_id {
                state.outbox.send_result(
                    id,
                    json!({
                        "sessionId": sid,
                        "configOptions": config_options,
                    }),
                );
            }

            state.outbox.send_session_update(
                &sid,
                json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [
                        { "name": "compact", "description": "Compress conversation history", "input": null },
                        { "name": "clear", "description": "Clear conversation history", "input": null },
                    ],
                }),
            );
        }

        "session/load" => {
            let sid = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let mcp_specs = http_mcp::parse_acp_mcp_servers(&params);
            if !mcp_specs.is_empty() && !sid.is_empty() {
                let hub = http_mcp::SessionMcpHub::connect(mcp_specs, state.http.clone()).await;
                state
                    .session_mcps
                    .lock()
                    .await
                    .insert(sid.clone(), Arc::new(hub));
            }

            let loaded = state.sessions.lock().await.get(&sid).cloned();
            let model = loaded
                .as_ref()
                .map(|s| s.model.clone())
                .unwrap_or_else(|| "default".to_string());

            if let Some(sess) = loaded {
                for msg in &sess.messages {
                    let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
                    let content = msg.get("content").and_then(|v| v.as_str()).unwrap_or("");
                    if content.is_empty() {
                        continue;
                    }
                    let update_kind = match role {
                        "user" => "user_message_chunk",
                        "assistant" => "agent_message_chunk",
                        _ => continue,
                    };
                    state.outbox.send_session_update(
                        &sid,
                        json!({
                            "sessionUpdate": update_kind,
                            "content": { "type": "text", "text": content },
                        }),
                    );
                }
            }

            let config_options = state.config_options_for(&model).await;
            if let Some(id) = req_id {
                state
                    .outbox
                    .send_result(id, json!({ "configOptions": config_options }));
            }
        }

        "session/set_config_option" => {
            let sid = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let config_id = params
                .get("configId")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let value = params
                .get("value")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let mut current_model = state
                .config
                .model
                .clone()
                .unwrap_or_else(|| "default".to_string());

            if config_id == "model" && !value.is_empty() {
                let mut sessions = state.sessions.lock().await;
                if let Some(sess) = sessions.get_mut(sid) {
                    sess.model = value.to_string();
                    save_persisted_session(sess);
                }
                current_model = value.to_string();
            }

            let config_options = state.config_options_for(&current_model).await;
            if let Some(id) = req_id {
                state
                    .outbox
                    .send_result(id, json!({ "configOptions": config_options }));
            }
        }

        "session/prompt" => {
            let Some(id) = req_id else {
                return;
            };
            let sid = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let user_text = extract_prompt_text(&params);

            // Spawn prompt execution so stdin remains responsive to session/cancel
            // and permission responses while the turn streams.
            let state_clone = state.clone();
            tokio::spawn(async move {
                run_prompt_turn(state_clone, id, sid, user_text).await;
            });
        }

        "session/cancel" => {
            let sid = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if let Some(flag) = state.active_cancels.lock().await.get(sid) {
                flag.store(true, Ordering::SeqCst);
            }
            if let Some(id) = req_id {
                state.outbox.send_result(id, json!({}));
            }
        }

        "_x.ai/session/rename" => {
            let sid = params.get("sessionId").and_then(|v| v.as_str()).unwrap_or("");
            let title = params.get("title").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(sess) = state.sessions.lock().await.get_mut(sid) {
                sess.title = title.to_string();
                save_persisted_session(sess);
            }
            if let Some(id) = req_id {
                state.outbox.send_result(id, json!({ "success": true }));
            }
        }

        "_x.ai/session/delete" => {
            let sid = params.get("sessionId").and_then(|v| v.as_str()).unwrap_or("");
            state.sessions.lock().await.remove(sid);
            delete_persisted_session(sid);
            if let Some(id) = req_id {
                state.outbox.send_result(id, json!({ "success": true }));
            }
        }

        "_x.ai/session/search" => {
            let q = params
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let sessions = state.sessions.lock().await;
            let mut hits = Vec::new();
            if !q.is_empty() {
                for s in sessions.values() {
                    let mut matched = s.title.to_lowercase().contains(&q);
                    if !matched {
                        matched = s.messages.iter().any(|m| {
                            m.get("content")
                                .and_then(|c| c.as_str())
                                .map(|t| t.to_lowercase().contains(&q))
                                .unwrap_or(false)
                        });
                    }
                    if matched {
                        hits.push(json!({
                            "sessionId": s.session_id,
                            "cwd": s.cwd,
                            "summary": s.title,
                            "score": 1.0,
                        }));
                    }
                }
            }
            if let Some(id) = req_id {
                state.outbox.send_result(id, json!({ "results": hits }));
            }
        }

        "_x.ai/session/info" => {
            let sid = params.get("sessionId").and_then(|v| v.as_str()).unwrap_or("");
            let model = state
                .sessions
                .lock()
                .await
                .get(sid)
                .map(|s| s.model.clone())
                .unwrap_or_else(|| "default".to_string());
            if let Some(id) = req_id {
                state.outbox.send_result(
                    id,
                    json!({
                        "model": model,
                        "context": { "used": 0, "total": 0, "percent": 0.0 },
                    }),
                );
            }
        }

        "_x.ai/billing" => {
            if let Some(id) = req_id {
                state
                    .outbox
                    .send_error(id, -32601, "Billing is not applicable for local/enterprise Hugind servers");
            }
        }

        "_x.ai/auth/info" => {
            if let Some(id) = req_id {
                state.outbox.send_result(
                    id,
                    json!({
                        "email": "local@hugind",
                        "firstName": "Hugind",
                        "lastName": "Local",
                        "teamName": state.config.server_url,
                        "principalType": "local",
                        "methodId": "hugind",
                    }),
                );
            }
        }

        _ => {
            if let Some(id) = req_id {
                state.outbox.send_result(id, json!({}));
            }
        }
    }
}

fn extract_prompt_text(params: &JsonValue) -> String {
    let mut parts = Vec::new();
    if let Some(blocks) = params.get("prompt").and_then(|v| v.as_array()) {
        for block in blocks {
            if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                parts.push(t.to_string());
            }
        }
    }
    parts.join("\n")
}

async fn run_prompt_turn(
    state: Arc<AcpState>,
    req_id: JsonValue,
    sid: String,
    user_text: String,
) {
    let cancel = Arc::new(AtomicBool::new(false));
    state
        .active_cancels
        .lock()
        .await
        .insert(sid.clone(), cancel.clone());

    let outcome = run_prompt_turn_inner(&state, &sid, &user_text, &cancel).await;

    state.active_cancels.lock().await.remove(&sid);

    match outcome {
        Ok((stop_reason, model_id)) => {
            state.outbox.send_result(
                req_id,
                json!({
                    "stopReason": stop_reason,
                    "_meta": {
                        "modelId": model_id,
                    },
                }),
            );
        }
        Err(e) => {
            state.outbox.send_error(req_id, -32000, e.to_string());
        }
    }
}

async fn run_prompt_turn_inner(
    state: &Arc<AcpState>,
    sid: &str,
    user_text: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(&'static str, String)> {
    // Load or initialize session
    let (cwd, model, mut history) = {
        let mut sessions = state.sessions.lock().await;
        let sess = sessions.entry(sid.to_string()).or_insert_with(|| PersistedSession {
            session_id: sid.to_string(),
            cwd: std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".to_string()),
            title: "New conversation".to_string(),
            updated_at: Utc::now().to_rfc3339(),
            model: state
                .config
                .model
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            messages: Vec::new(),
        });

        // Handle built-in slash commands
        let trimmed = user_text.trim();
        if trimmed == "/clear" {
            sess.messages.clear();
            sess.updated_at = Utc::now().to_rfc3339();
            save_persisted_session(sess);
            state.outbox.send_session_update(
                sid,
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Conversation history cleared." },
                }),
            );
            return Ok(("end_turn", sess.model.clone()));
        }
        if trimmed == "/compact" {
            if sess.messages.len() > 6 {
                let keep = sess.messages.split_off(sess.messages.len() - 6);
                sess.messages = keep;
                save_persisted_session(sess);
            }
            state.outbox.send_session_update(
                sid,
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Compacted conversation history to recent turns." },
                }),
            );
            return Ok(("end_turn", sess.model.clone()));
        }

        if sess.title == "New conversation" && !trimmed.is_empty() {
            sess.title = crate::core::runtime::util::truncate_utf8_prefix(trimmed, 48).to_string();
        }
        sess.messages.push(json!({ "role": "user", "content": user_text }));
        sess.updated_at = Utc::now().to_rfc3339();
        (sess.cwd.clone(), sess.model.clone(), sess.messages.clone())
    };

    let system_prompt = build_coding_system_prompt(&cwd);
    let mcp_hub = state.session_mcps.lock().await.get(sid).cloned();
    let mut tool_defs = tools::openai_tool_definitions();
    if let Some(hub) = &mcp_hub {
        tool_defs.extend(hub.openai_tool_definitions());
    }
    let cwd_path = PathBuf::from(&cwd);

    for turn in 0..state.config.max_turns {
        if cancel.load(Ordering::SeqCst) {
            return Ok(("cancelled", model));
        }

        let mut req_messages = Vec::with_capacity(history.len() + 1);
        req_messages.push(json!({ "role": "system", "content": system_prompt }));
        req_messages.extend(prune_stale_browser_snapshots(&history, 2));

        let outbox_thought = state.outbox.clone();
        let outbox_text = state.outbox.clone();
        let sid_thought = sid.to_string();
        let sid_text = sid.to_string();

        let turn_res = stream::stream_chat_turn(
            &state.http,
            &state.config.server_url,
            state.config.api_key.as_deref(),
            &model,
            sid,
            &req_messages,
            &tool_defs,
            cancel,
            move |thought| {
                outbox_thought.send_session_update(
                    &sid_thought,
                    json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": thought },
                    }),
                );
            },
            move |text| {
                outbox_text.send_session_update(
                    &sid_text,
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": text },
                    }),
                );
            },
        )
        .await?;

        if turn_res.cancelled {
            return Ok(("cancelled", model));
        }

        if turn_res.tool_calls.is_empty() {
            if !turn_res.text.is_empty() {
                history.push(json!({ "role": "assistant", "content": turn_res.text }));
            }
            break;
        }

        // Record assistant turn with tool_calls (thinking already stripped)
        let tc_json: Vec<JsonValue> = turn_res
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".to_string()),
                    }
                })
            })
            .collect();
        history.push(json!({
            "role": "assistant",
            "content": turn_res.text,
            "tool_calls": tc_json,
        }));

        // Execute each tool call and report live ACP tool_call updates
        for (idx, tc) in turn_res.tool_calls.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                return Ok(("cancelled", model));
            }

            let acp_tc_id = format!("tc-{}-{}-{}", turn, idx, tc.id);
            let title = tools::tool_title(&tc.name, &tc.arguments);
            let kind = tools::tool_kind(&tc.name);

            state.outbox.send_session_update(
                sid,
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": acp_tc_id,
                    "title": title,
                    "kind": kind,
                    "status": "in_progress",
                }),
            );

            // Request user approval for shell commands via Desk420's permission UI
            if tools::requires_permission(&tc.name) {
                let allowed = state
                    .request_permission(sid, &acp_tc_id, &tc.name, &title, &tc.arguments)
                    .await;
                if !allowed {
                    state.outbox.send_session_update(
                        sid,
                        json!({
                            "sessionUpdate": "tool_call",
                            "toolCallId": acp_tc_id,
                            "title": title,
                            "kind": kind,
                            "status": "failed",
                            "_meta": { "toolNotRun": "rejected" },
                        }),
                    );
                    history.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "name": tc.name,
                        "content": "Tool execution was rejected by the user.",
                    }));
                    continue;
                }
            }

            let is_mcp_tool = mcp_hub
                .as_ref()
                .map(|h| h.has_tool(&tc.name))
                .unwrap_or(false);

            let exec = if is_mcp_tool {
                let hub = mcp_hub.as_ref().unwrap();
                match hub.call_tool(&tc.name, &tc.arguments).await {
                    Ok((output, ok)) => tools::ToolExecResult {
                        output,
                        ok,
                        kind: "other",
                        diff: None,
                        exit_code: None,
                    },
                    Err(e) => tools::ToolExecResult {
                        output: format!("Error: {}", e),
                        ok: false,
                        kind: "other",
                        diff: None,
                        exit_code: None,
                    },
                }
            } else {
                tools::execute_tool(&tc.name, &tc.arguments, &cwd_path).await
            };
            let status = if exec.ok { "completed" } else { "failed" };

            let mut update = json!({
                "sessionUpdate": "tool_call",
                "toolCallId": acp_tc_id,
                "title": title,
                "kind": exec.kind,
                "status": status,
            });

            if let Some(diff) = &exec.diff {
                update["content"] = json!([{
                    "type": "diff",
                    "path": diff.path,
                    "oldText": diff.old_text,
                    "newText": diff.new_text,
                }]);
                update["rawOutput"] = json!({
                    "type": "SearchReplace",
                    "EditsApplied": {
                        "old_string": diff.old_text,
                        "new_string": diff.new_text,
                    }
                });
            } else if tc.name == "bash" {
                update["rawOutput"] = json!({
                    "type": "Bash",
                    "output_for_prompt": exec.output,
                    "exit_code": exec.exit_code.unwrap_or(0),
                });
            }

            state.outbox.send_session_update(sid, update);

            history.push(json!({
                "role": "tool",
                "tool_call_id": tc.id,
                "name": tc.name,
                "content": exec.output,
            }));
        }
    }

    // Persist updated session history
    {
        let mut sessions = state.sessions.lock().await;
        if let Some(sess) = sessions.get_mut(sid) {
            sess.messages = history;
            sess.updated_at = Utc::now().to_rfc3339();
            save_persisted_session(sess);
        }
    }

    Ok(("end_turn", model))
}

/// Collapse older `browser_snapshot` tool outputs in conversation history so
/// multi-step browser automation stays compact in the LLM's context window.
/// Keeps the most recent `keep_recent` snapshots intact.
fn prune_stale_browser_snapshots(history: &[JsonValue], keep_recent: usize) -> Vec<JsonValue> {
    let snapshot_indices: Vec<usize> = history
        .iter()
        .enumerate()
        .filter_map(|(idx, msg)| {
            let is_tool = msg.get("role").and_then(|v| v.as_str()) == Some("tool");
            let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if is_tool && name.contains("browser_snapshot") {
                Some(idx)
            } else {
                None
            }
        })
        .collect();

    if snapshot_indices.len() <= keep_recent {
        return history.to_vec();
    }

    let cutoff = snapshot_indices.len() - keep_recent;
    let to_prune: std::collections::HashSet<usize> =
        snapshot_indices[..cutoff].iter().copied().collect();

    history
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            if !to_prune.contains(&idx) {
                return msg.clone();
            }
            let url = msg
                .get("content")
                .and_then(|c| c.as_str())
                .and_then(|s| serde_json::from_str::<JsonValue>(s).ok())
                .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(String::from))
                .unwrap_or_else(|| "previous page".to_string());

            let mut collapsed = msg.clone();
            collapsed["content"] = json!(format!(
                "[previous browser_snapshot on {} omitted to save context — call browser_snapshot again if needed]",
                url
            ));
            collapsed
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::prune_stale_browser_snapshots;
    use serde_json::json;

    #[test]
    fn prunes_older_browser_snapshots_while_keeping_latest_two() {
        let history = vec![
            json!({"role": "tool", "name": "browser_snapshot", "content": "{\"url\":\"https://desk/1\",\"text\":\"huge old page 1\"}"}),
            json!({"role": "tool", "name": "browser_snapshot", "content": "{\"url\":\"https://desk/2\",\"text\":\"page 2\"}"}),
            json!({"role": "tool", "name": "browser_snapshot", "content": "{\"url\":\"https://desk/3\",\"text\":\"page 3\"}"}),
        ];

        let pruned = prune_stale_browser_snapshots(&history, 2);
        assert!(pruned[0]["content"].as_str().unwrap().contains("omitted"));
        assert!(pruned[0]["content"].as_str().unwrap().contains("https://desk/1"));
        assert!(pruned[1]["content"].as_str().unwrap().contains("page 2"));
        assert!(pruned[2]["content"].as_str().unwrap().contains("page 3"));
    }
}
