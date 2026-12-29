use anyhow::{Result, bail};
use serde_json::{Value as JsonValue, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone)]
pub struct HttpMcpServerSpec {
    pub name: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct DiscoveredMcpTool {
    pub server_name: String,
    pub name: String,
    pub description: String,
    pub parameters: JsonValue,
}

pub struct HttpMcpClient {
    spec: HttpMcpServerSpec,
    http: reqwest::Client,
    next_id: AtomicU64,
    mcp_session_id: parking_lot::Mutex<Option<String>>,
}

impl HttpMcpClient {
    pub fn new(spec: HttpMcpServerSpec, http: reqwest::Client) -> Self {
        Self {
            spec,
            http,
            next_id: AtomicU64::new(1),
            mcp_session_id: parking_lot::Mutex::new(None),
        }
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub async fn initialize(&self) -> Result<()> {
        let params = json!({
            "protocolVersion": "2024-11-05",
            "clientInfo": { "name": "hugind-acp", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": {},
        });
        let _ = self.request("initialize", params).await?;
        let _ = self.notify("notifications/initialized", json!({})).await;
        Ok(())
    }

    pub async fn list_tools(&self) -> Result<Vec<DiscoveredMcpTool>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            if let Some(items) = result.get("tools").and_then(|v| v.as_array()) {
                for item in items {
                    let name = item
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if name.is_empty() {
                        continue;
                    }
                    let description = item
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let parameters = item
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                    out.push(DiscoveredMcpTool {
                        server_name: self.spec.name.clone(),
                        name,
                        description,
                        parameters,
                    });
                }
            }
            cursor = result
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from);
            if cursor.is_none() {
                break;
            }
        }

        Ok(out)
    }

    pub async fn call_tool(&self, name: &str, args: &JsonValue) -> Result<(String, bool)> {
        let params = json!({
            "name": name,
            "arguments": args,
        });
        let result = self.request("tools/call", params).await?;
        let is_error = result
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let text = extract_mcp_tool_text(&result);
        Ok((text, !is_error))
    }

    async fn request(&self, method: &str, params: JsonValue) -> Result<JsonValue> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let mut req = self
            .http
            .post(&self.spec.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .timeout(std::time::Duration::from_secs(60))
            .json(&payload);

        for (k, v) in &self.spec.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(sid) = self.mcp_session_id.lock().clone() {
            req = req.header("Mcp-Session-Id", sid);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("HTTP MCP '{}' request failed: {}", self.spec.name, e))?;

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.mcp_session_id.lock() = Some(sid.to_string());
        }

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("HTTP MCP '{}' returned {}: {}", self.spec.name, status, body);
        }

        let body_text = resp.text().await.unwrap_or_default();
        let rpc_val = parse_json_or_sse_response(&body_text)?;

        if let Some(err) = rpc_val.get("error") {
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown MCP error");
            bail!("MCP error from '{}': {}", self.spec.name, msg);
        }

        Ok(rpc_val.get("result").cloned().unwrap_or(JsonValue::Null))
    }

    async fn notify(&self, method: &str, params: JsonValue) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut req = self
            .http
            .post(&self.spec.url)
            .header("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(10))
            .json(&payload);
        for (k, v) in &self.spec.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(sid) = self.mcp_session_id.lock().clone() {
            req = req.header("Mcp-Session-Id", sid);
        }
        let _ = req.send().await;
        Ok(())
    }
}

/// Manages HTTP MCP servers attached to an ACP session (e.g. `desk420-browser`).
#[derive(Default)]
pub struct SessionMcpHub {
    clients: HashMap<String, HttpMcpClient>,
    tools: Vec<DiscoveredMcpTool>,
    tool_to_server: HashMap<String, String>,
}

impl SessionMcpHub {
    pub async fn connect(specs: Vec<HttpMcpServerSpec>, http: reqwest::Client) -> Self {
        let mut hub = Self::default();
        for spec in specs {
            let name = spec.name.clone();
            let client = HttpMcpClient::new(spec, http.clone());
            if client.initialize().await.is_err() {
                continue;
            }
            if let Ok(discovered) = client.list_tools().await {
                for tool in discovered {
                    hub.tool_to_server
                        .insert(tool.name.clone(), name.clone());
                    hub.tools.push(tool);
                }
            }
            hub.clients.insert(name, client);
        }
        hub
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tool_to_server.contains_key(name)
    }

    pub fn openai_tool_definitions(&self) -> Vec<JsonValue> {
        self.tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect()
    }

    pub async fn call_tool(&self, name: &str, args: &JsonValue) -> Result<(String, bool)> {
        let Some(server) = self.tool_to_server.get(name) else {
            bail!("Unknown MCP tool '{}'", name);
        };
        let Some(client) = self.clients.get(server) else {
            bail!("MCP server '{}' is not connected", server);
        };
        client.call_tool(name, args).await
    }
}

/// Parse ACP `mcpServers` entries from `session/new` or `session/load`.
pub fn parse_acp_mcp_servers(params: &JsonValue) -> Vec<HttpMcpServerSpec> {
    let mut specs = Vec::new();
    let Some(arr) = params.get("mcpServers").and_then(|v| v.as_array()) else {
        return specs;
    };

    for item in arr {
        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("http");
        if kind != "http" && kind != "streamable-http" {
            continue;
        }
        let Some(url) = item.get("url").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("mcp")
            .to_string();

        let mut headers = Vec::new();
        if let Some(hdr_arr) = item.get("headers").and_then(|v| v.as_array()) {
            for h in hdr_arr {
                if let (Some(k), Some(v)) = (
                    h.get("name").and_then(|v| v.as_str()),
                    h.get("value").and_then(|v| v.as_str()),
                ) {
                    headers.push((k.to_string(), v.to_string()));
                }
            }
        } else if let Some(hdr_obj) = item.get("headers").and_then(|v| v.as_object()) {
            for (k, v) in hdr_obj {
                if let Some(vs) = v.as_str() {
                    headers.push((k.clone(), vs.to_string()));
                }
            }
        }

        specs.push(HttpMcpServerSpec {
            name,
            url: url.to_string(),
            headers,
        });
    }

    specs
}

fn parse_json_or_sse_response(body: &str) -> Result<JsonValue> {
    let trimmed = body.trim();
    if let Ok(v) = serde_json::from_str::<JsonValue>(trimmed) {
        return Ok(v);
    }
    // Streamable HTTP MCP may return `event: message\ndata: {...}`
    for line in trimmed.lines().rev() {
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(v) = serde_json::from_str::<JsonValue>(data.trim()) {
                return Ok(v);
            }
        }
    }
    bail!("Invalid JSON-RPC response from HTTP MCP server")
}

pub fn extract_mcp_tool_text(result: &JsonValue) -> String {
    if let Some(arr) = result.get("content").and_then(|v| v.as_array()) {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                parts.push(text.to_string());
            } else if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                parts.push("[image screenshot captured]".to_string());
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    serde_json::to_string(result).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_desk420_http_mcp_server_entry() {
        let params = json!({
            "cwd": "/tmp",
            "mcpServers": [
                {
                    "type": "http",
                    "name": "desk420-browser",
                    "url": "http://127.0.0.1:9123/mcp",
                    "headers": [
                        { "name": "Authorization", "value": "Bearer abc123" }
                    ]
                }
            ]
        });

        let specs = parse_acp_mcp_servers(&params);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "desk420-browser");
        assert_eq!(specs[0].url, "http://127.0.0.1:9123/mcp");
        assert_eq!(
            specs[0].headers,
            vec![("Authorization".to_string(), "Bearer abc123".to_string())]
        );
    }

    #[test]
    fn extracts_text_from_mcp_tool_result() {
        let res = json!({
            "content": [
                { "type": "text", "text": "{\"title\":\"Dashboard\",\"elements\":[\"[e1] button \\\"Save\\\"\"]}" }
            ],
            "isError": false
        });
        let text = extract_mcp_tool_text(&res);
        assert!(text.contains("Dashboard"));
        assert!(text.contains("[e1]"));
    }
}
