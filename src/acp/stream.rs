use anyhow::{Result, bail};
use futures::StreamExt;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A completed tool call from either native OpenAI `tool_calls` deltas or
/// fallback text `<tool_call>` tags.
#[derive(Debug, Clone)]
pub struct StreamedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: JsonValue,
}

#[derive(Debug, Clone)]
pub struct StreamTurnResult {
    /// Clean assistant text (with thinking blocks and tool-call tags stripped).
    pub text: String,
    /// Structured tool calls requested by the model.
    pub tool_calls: Vec<StreamedToolCall>,
    /// Whether the turn was cancelled mid-stream.
    pub cancelled: bool,
}

/// Demuxes raw streaming text into live `thought` vs `text` chunks across
/// both Qwen (`<think>...</think>`) and Gemma (`<|channel>thought...<channel|>`).
pub struct ThinkingDemuxer {
    buf: String,
    in_thought: Option<&'static str>, // holds the expected close tag when inside thinking
}

impl ThinkingDemuxer {
    const PAIRS: &'static [(&'static str, &'static str)] = &[
        ("<think>", "</think>"),
        ("<|channel>thought", "<channel|>"),
    ];
    const MAX_TAG_LEN: usize = 17; // "<|channel>thought".len()

    pub fn new() -> Self {
        Self {
            buf: String::new(),
            in_thought: None,
        }
    }

    /// Push a chunk of streamed text; invokes `on_thought` / `on_text` for any
    /// text that can be emitted immediately.
    pub fn push<FT, FM>(&mut self, chunk: &str, mut on_thought: FT, mut on_text: FM)
    where
        FT: FnMut(&str),
        FM: FnMut(&str),
    {
        self.buf.push_str(chunk);

        loop {
            if let Some(close_tag) = self.in_thought {
                if let Some(pos) = self.buf.find(close_tag) {
                    if pos > 0 {
                        on_thought(&self.buf[..pos]);
                    }
                    self.buf.drain(..pos + close_tag.len());
                    self.in_thought = None;
                    continue;
                }
                let keep = close_tag.len().saturating_sub(1);
                let emit_len = safe_prefix_len(&self.buf, keep);
                if emit_len > 0 {
                    on_thought(&self.buf[..emit_len]);
                    self.buf.drain(..emit_len);
                }
                break;
            } else {
                // Find earliest open tag
                let earliest = Self::PAIRS
                    .iter()
                    .filter_map(|&(open, close)| self.buf.find(open).map(|pos| (pos, open, close)))
                    .min_by_key(|(pos, _, _)| *pos);

                if let Some((pos, open, close)) = earliest {
                    if pos > 0 {
                        on_text(&self.buf[..pos]);
                    }
                    self.buf.drain(..pos + open.len());
                    self.in_thought = Some(close);
                    continue;
                }

                let keep = Self::MAX_TAG_LEN.saturating_sub(1);
                let emit_len = safe_prefix_len(&self.buf, keep);
                if emit_len > 0 {
                    on_text(&self.buf[..emit_len]);
                    self.buf.drain(..emit_len);
                }
                break;
            }
        }
    }

    /// Flush any buffered tail at end-of-stream.
    pub fn finish<FT, FM>(&mut self, mut on_thought: FT, mut on_text: FM)
    where
        FT: FnMut(&str),
        FM: FnMut(&str),
    {
        if self.buf.is_empty() {
            return;
        }
        let rest = std::mem::take(&mut self.buf);
        if self.in_thought.is_some() {
            on_thought(&rest);
        } else {
            on_text(&rest);
        }
    }
}

fn safe_prefix_len(s: &str, keep_tail: usize) -> usize {
    if s.len() <= keep_tail {
        return 0;
    }
    let mut cut = s.len() - keep_tail;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Stream a single `/v1/chat/completions` turn from a local or centralized Hugind server.
pub async fn stream_chat_turn<FT, FM>(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    session_id: &str,
    messages: &[JsonValue],
    tools: &[JsonValue],
    cancel: &Arc<AtomicBool>,
    mut on_thought: FT,
    mut on_text: FM,
) -> Result<StreamTurnResult>
where
    FT: FnMut(&str),
    FM: FnMut(&str),
{
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let mut body = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "max_tokens": 4096,
    });
    if !tools.is_empty() {
        body["tools"] = serde_json::json!(tools);
    }

    let mut req = client.post(&url).json(&body).header("X-Session-ID", session_id);
    if let Some(key) = api_key {
        if !key.trim().is_empty() {
            req = req.bearer_auth(key.trim());
        }
    }

    let resp = req
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("LLM request to {} failed: {}", url, e))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        bail!("LLM server error {}: {}", status, text);
    }

    let mut demux = ThinkingDemuxer::new();
    let mut raw_text = String::new();
    let mut line_buf = String::new();
    let mut partial_tools: BTreeMap<u32, PartialToolCall> = BTreeMap::new();
    let mut stream = resp.bytes_stream();
    let mut cancelled = false;

    while let Some(item) = stream.next().await {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        let chunk = item.map_err(|e| anyhow::anyhow!("LLM stream error: {}", e))?;
        line_buf.push_str(&String::from_utf8_lossy(&chunk));

        while let Some(nl) = line_buf.find('\n') {
            let line = line_buf[..nl].trim_end_matches('\r').to_string();
            line_buf.drain(..=nl);
            process_sse_line(
                &line,
                &mut demux,
                &mut raw_text,
                &mut partial_tools,
                &mut on_thought,
                &mut on_text,
            );
        }
    }

    if !cancelled && !line_buf.is_empty() {
        process_sse_line(
            line_buf.trim_end_matches('\r'),
            &mut demux,
            &mut raw_text,
            &mut partial_tools,
            &mut on_thought,
            &mut on_text,
        );
    }

    demux.finish(&mut on_thought, &mut on_text);

    // Prefer structured OpenAI tool_calls if the server emitted them; otherwise
    // fall back to parsing `<tool_call>` tags from text (for older servers).
    let mut tool_calls: Vec<StreamedToolCall> = partial_tools
        .into_iter()
        .enumerate()
        .filter_map(|(i, (_, p))| {
            if p.name.is_empty() {
                return None;
            }
            let id = if p.id.is_empty() {
                format!("call_{}", i)
            } else {
                p.id
            };
            let arguments = serde_json::from_str::<JsonValue>(&p.arguments)
                .unwrap_or_else(|_| serde_json::json!({}));
            Some(StreamedToolCall {
                id,
                name: p.name,
                arguments,
            })
        })
        .collect();

    let clean_text = if tool_calls.is_empty() {
        let stripped_think = crate::core::orchestrator::agentic::strip_thinking(&raw_text);
        let fallback = crate::core::orchestrator::agentic::parse_tool_calls(&stripped_think);
        if !fallback.is_empty() {
            tool_calls = fallback
                .into_iter()
                .enumerate()
                .map(|(i, tc)| StreamedToolCall {
                    id: format!("call_{}", i),
                    name: tc.name,
                    arguments: tc.args,
                })
                .collect();
        }
        crate::core::orchestrator::agentic::strip_tool_calls(&stripped_think)
    } else {
        crate::core::orchestrator::agentic::strip_thinking(&raw_text)
    };

    Ok(StreamTurnResult {
        text: clean_text,
        tool_calls,
        cancelled,
    })
}

fn process_sse_line<FT, FM>(
    line: &str,
    demux: &mut ThinkingDemuxer,
    raw_text: &mut String,
    partial_tools: &mut BTreeMap<u32, PartialToolCall>,
    on_thought: &mut FT,
    on_text: &mut FM,
) where
    FT: FnMut(&str),
    FM: FnMut(&str),
{
    let Some(data_str) = line.strip_prefix("data: ") else {
        return;
    };
    let trimmed = data_str.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return;
    }
    let Ok(val) = serde_json::from_str::<JsonValue>(trimmed) else {
        return;
    };
    let Some(delta) = val
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("delta"))
    else {
        return;
    };

    if let Some(content) = delta.get("content").and_then(|c| c.as_str()) {
        if !content.is_empty() {
            raw_text.push_str(content);
            demux.push(content, |t| on_thought(t), |m| on_text(m));
        }
    }

    if let Some(tc_arr) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for item in tc_arr {
            let idx = item.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let entry = partial_tools.entry(idx).or_default();
            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                entry.id.push_str(id);
            }
            if let Some(func) = item.get("function") {
                if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                    entry.name.push_str(name);
                }
                if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                    entry.arguments.push_str(args);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ThinkingDemuxer;

    #[test]
    fn demuxer_splits_qwen_thinking_across_chunks() {
        let mut d = ThinkingDemuxer::new();
        let mut thoughts = String::new();
        let mut texts = String::new();

        for chunk in ["<thi", "nk>plan ", "step 1</th", "ink>Hello ", "world!"] {
            d.push(chunk, |t| thoughts.push_str(t), |m| texts.push_str(m));
        }
        d.finish(|t| thoughts.push_str(t), |m| texts.push_str(m));

        assert_eq!(thoughts, "plan step 1");
        assert_eq!(texts, "Hello world!");
    }

    #[test]
    fn demuxer_splits_gemma_thinking_across_chunks() {
        let mut d = ThinkingDemuxer::new();
        let mut thoughts = String::new();
        let mut texts = String::new();

        for chunk in ["<|chan", "nel>thought", " reasoning", "<chan", "nel|>Answer."] {
            d.push(chunk, |t| thoughts.push_str(t), |m| texts.push_str(m));
        }
        d.finish(|t| thoughts.push_str(t), |m| texts.push_str(m));

        assert_eq!(thoughts, " reasoning");
        assert_eq!(texts, "Answer.");
    }
}
